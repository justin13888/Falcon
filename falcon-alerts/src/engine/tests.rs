#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{
    AlertChannelId, AlertRuleId, ArmingMode, ArmingTransition, BroadcastEventBus, CameraId,
    QuietHours, ReviewItemId, ReviewSeverity, Weekday,
};

use super::*;
use crate::testing::{FakeStore, TestClock};
use falcon_core::{AlertAudience, AlertTrigger};
use jiff::Timestamp;

/// 2026-12-07T12:00:00Z, a Monday noon.
fn noon() -> Timestamp {
    "2026-12-07T12:00:00Z".parse().unwrap()
}

struct Rig {
    store: Arc<FakeStore>,
    clock: Arc<TestClock>,
    bus: Arc<dyn EventBus>,
    wake: Arc<Notify>,
    engine: AlertEngine,
    camera: CameraId,
    user: UserId,
}

impl Rig {
    fn new() -> Self {
        let store = Arc::new(FakeStore::default());
        let clock = Arc::new(TestClock::at(noon()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let wake = Arc::new(Notify::new());
        let engine = AlertEngine::new(store.clone(), bus.clone(), clock.clone(), wake.clone());
        let camera = CameraId::new();
        store.cameras.lock().unwrap().insert(camera, "Front".into());
        let user = UserId::new();
        store
            .audiences
            .lock()
            .unwrap()
            .insert(user, AlertAudience::All);
        Self {
            store,
            clock,
            bus,
            wake,
            engine,
            camera,
            user,
        }
    }

    /// A rule of `user` for every alert, armed home and away.
    fn rule(&self, user: UserId) -> AlertRule {
        AlertRule {
            id: AlertRuleId::new(),
            user_id: user,
            name: "Everything".into(),
            enabled: true,
            triggers: vec![AlertTrigger::ReviewItem],
            cameras: Vec::new(),
            camera_groups: Vec::new(),
            labels: Vec::new(),
            zones: Vec::new(),
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Home, ArmingMode::Away],
            faults_follow_arming: false,
            camera_offline_seconds: 30,
            replication_lag_seconds: 3_600,
            cooldown_seconds: 0,
            quiet_hours: None,
            created_at: noon(),
            updated_at: noon(),
        }
    }

    fn add_rule(&self, rule: AlertRule) -> AlertRule {
        self.store.rules.lock().unwrap().push(rule.clone());
        rule
    }

    fn add_channel(&self, user: UserId, kind: AlertChannelKind) -> AlertChannelId {
        let id = AlertChannelId::new();
        self.store.channels.lock().unwrap().push(AlertChannel {
            id,
            user_id: user,
            name: kind.as_str().into(),
            kind,
            url: "http://example.invalid/".into(),
            secret: None,
            created_at: noon(),
        });
        id
    }

    fn item(&self) -> ReviewItemRow {
        ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: self.camera,
            severity: ReviewSeverity::Alert,
            started_at: noon(),
            ended_at: None,
            labels: vec!["person".into()],
            label_scores: std::collections::BTreeMap::new(),
            zones: vec!["porch".into()],
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        }
    }

    fn arm(&self, mode: ArmingMode) {
        let mut arming = self.store.arming.lock().unwrap();
        arming.mode = mode;
        arming.set_at = self.clock.now();
    }
}

/// A matching rule records one notification with a delivery per channel,
/// publishes it for SSE, and wakes the outbox.
#[tokio::test]
async fn a_match_is_recorded_streamed_and_queued() {
    let rig = Rig::new();
    let mut events = rig.bus.subscribe();
    let rule = rig.add_rule(rig.rule(rig.user));
    let hook = rig.add_channel(rig.user, AlertChannelKind::Webhook);
    let push = rig.add_channel(rig.user, AlertChannelKind::UnifiedPush);
    let item = rig.item();

    let raised = rig.engine.review_item(&item).await.unwrap();
    assert_eq!(raised.len(), 1);
    let n = &raised[0];
    assert_eq!(
        (n.user_id, n.rule_id, n.camera_id, n.review_item_id),
        (rig.user, Some(rule.id), Some(rig.camera), Some(item.id))
    );
    assert_eq!(n.title, "Person at Front");
    assert_eq!(n.body, "Everything · in porch");
    assert!(!n.quiet && !n.test);
    assert_eq!(rig.store.notifications(), raised);
    let mut owed: Vec<_> = rig
        .store
        .deliveries()
        .iter()
        .map(|d| d.channel_id)
        .collect();
    owed.sort();
    let mut want = vec![hook, push];
    want.sort();
    assert_eq!(owed, want);
    assert!(
        rig.store
            .deliveries()
            .iter()
            .all(|d| d.state == DeliveryState::Pending
                && d.next_attempt_at == noon()
                && d.notification_id == n.id)
    );

    let event = events.next().await.unwrap();
    assert_eq!(event.payload, EventPayload::AlertNotification(n.clone()));
    // The wake left a permit: the outbox would not wait for its poll.
    tokio::time::timeout(std::time::Duration::from_secs(1), rig.wake.notified())
        .await
        .unwrap();
}

/// A user hears about an item once, however often it is written, and
/// only through their oldest matching rule; another user hears too.
#[tokio::test]
async fn one_notification_per_user_and_item() {
    let rig = Rig::new();
    let first = rig.add_rule(rig.rule(rig.user));
    rig.add_rule(rig.rule(rig.user));
    let other = UserId::new();
    rig.store
        .audiences
        .lock()
        .unwrap()
        .insert(other, AlertAudience::All);
    rig.add_rule(rig.rule(other));
    let mut item = rig.item();

    let raised = rig.engine.review_item(&item).await.unwrap();
    assert_eq!(raised.len(), 2);
    assert_eq!(raised[0].rule_id, Some(first.id));
    assert_eq!(raised[1].user_id, other);

    item.labels.push("dog".into());
    item.ended_at = Some(noon());
    assert!(rig.engine.review_item(&item).await.unwrap().is_empty());
    assert_eq!(rig.store.notifications().len(), 2);
}

/// Within its cooldown a rule stays silent about the same camera, but not
/// about another; after it, it speaks again.
#[tokio::test]
async fn cooldown_is_per_rule_and_camera() {
    let rig = Rig::new();
    rig.add_rule(AlertRule {
        cooldown_seconds: 60,
        ..rig.rule(rig.user)
    });
    assert_eq!(rig.engine.review_item(&rig.item()).await.unwrap().len(), 1);
    rig.clock.advance(SignedDuration::from_secs(59));
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );

    let elsewhere = CameraId::new();
    let other_item = ReviewItemRow {
        camera_id: elsewhere,
        ..rig.item()
    };
    let raised = rig.engine.review_item(&other_item).await.unwrap();
    assert_eq!(raised.len(), 1);
    // A camera removed since is named as such.
    assert_eq!(raised[0].title, "Person at a removed camera");

    rig.clock.advance(SignedDuration::from_secs(1));
    assert_eq!(rig.engine.review_item(&rig.item()).await.unwrap().len(), 1);
}

/// Inside quiet hours the notification is recorded and streamed, marked
/// quiet, and sent to webhooks but not pushed to phones.
#[tokio::test]
async fn quiet_hours_hold_back_push_only() {
    let rig = Rig::new();
    rig.add_rule(AlertRule {
        // 11:00 to 13:00 UTC around the rig's noon.
        quiet_hours: Some(QuietHours {
            start_minute: 11 * 60,
            end_minute: 13 * 60,
            utc_offset_minutes: 0,
        }),
        ..rig.rule(rig.user)
    });
    let hook = rig.add_channel(rig.user, AlertChannelKind::Webhook);
    rig.add_channel(rig.user, AlertChannelKind::UnifiedPush);

    let raised = rig.engine.review_item(&rig.item()).await.unwrap();
    assert!(raised[0].quiet);
    let owed: Vec<_> = rig
        .store
        .deliveries()
        .iter()
        .map(|d| d.channel_id)
        .collect();
    assert_eq!(owed, vec![hook]);

    rig.clock.set("2026-12-07T13:00:00Z".parse().unwrap());
    let raised = rig.engine.review_item(&rig.item()).await.unwrap();
    assert!(!raised[0].quiet);
    assert_eq!(rig.store.deliveries().len(), 3);
}

/// A rule fires only in the modes it is armed for, off silences all, and
/// a schedule switches the mode without anyone setting it.
#[tokio::test]
async fn arming_modes_and_schedules_gate_rules() {
    let rig = Rig::new();
    rig.add_rule(AlertRule {
        arming_modes: vec![ArmingMode::Away],
        ..rig.rule(rig.user)
    });
    rig.arm(ArmingMode::Home);
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );
    rig.arm(ArmingMode::Off);
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );

    // Weekdays at 12:30 the house arms away.
    rig.store
        .arming
        .lock()
        .unwrap()
        .schedule
        .push(ArmingTransition {
            days: Weekday::ALL.into_iter().take(5).collect(),
            minute: 12 * 60 + 30,
            mode: ArmingMode::Away,
        });
    rig.clock.advance(SignedDuration::from_mins(29));
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );
    rig.clock.advance(SignedDuration::from_mins(1));
    assert_eq!(rig.engine.review_item(&rig.item()).await.unwrap().len(), 1);
}

/// A user hears only about cameras they may see now: their grants, read
/// at evaluation; a deleted or disabled account hears nothing.
#[tokio::test]
async fn grants_decide_who_hears() {
    let rig = Rig::new();
    rig.add_rule(rig.rule(rig.user));
    rig.store.audiences.lock().unwrap().insert(
        rig.user,
        AlertAudience::Only([CameraId::new()].into_iter().collect()),
    );
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );
    rig.store.audiences.lock().unwrap().insert(
        rig.user,
        AlertAudience::Only([rig.camera].into_iter().collect()),
    );
    assert_eq!(rig.engine.review_item(&rig.item()).await.unwrap().len(), 1);
    rig.store.audiences.lock().unwrap().remove(&rig.user);
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );
}

/// A rule scoped to a camera group hears about the group's members as they
/// are when the item is evaluated, and never about anything else, even
/// once its group is gone.
#[tokio::test]
async fn group_scoped_rules_follow_current_membership() {
    let rig = Rig::new();
    let outside = falcon_core::CameraGroupId::new();
    rig.add_rule(AlertRule {
        camera_groups: vec![outside],
        ..rig.rule(rig.user)
    });
    // Not yet a member: silent.
    assert!(
        rig.engine
            .review_item(&rig.item())
            .await
            .unwrap()
            .is_empty()
    );
    rig.store
        .groups
        .lock()
        .unwrap()
        .insert(rig.camera, vec![outside]);
    assert_eq!(rig.engine.review_item(&rig.item()).await.unwrap().len(), 1);
    // Removed from the group (or the group deleted): silent again.
    rig.store.groups.lock().unwrap().remove(&rig.camera);
    let later = ReviewItemRow {
        id: ReviewItemId::new(),
        ..rig.item()
    };
    assert!(rig.engine.review_item(&later).await.unwrap().is_empty());
}

/// A test notification goes to every channel and the stream, and is never
/// taken for a duplicate.
#[tokio::test]
async fn a_test_notification_reaches_every_channel() {
    let rig = Rig::new();
    let mut events = rig.bus.subscribe();
    rig.add_channel(rig.user, AlertChannelKind::Webhook);
    rig.add_channel(rig.user, AlertChannelKind::UnifiedPush);
    let first = rig.engine.send_test(rig.user).await.unwrap();
    let second = rig.engine.send_test(rig.user).await.unwrap();
    assert!(first.test && first.rule_id.is_none() && first.review_item_id.is_none());
    assert_eq!(rig.store.notifications(), vec![first.clone(), second]);
    assert_eq!(rig.store.deliveries().len(), 4);
    let event = events.next().await.unwrap();
    assert_eq!(event.payload, EventPayload::AlertNotification(first));
}

/// The run loop evaluates review items off the bus and stops on cancel.
#[tokio::test]
async fn the_run_loop_follows_the_bus() {
    let rig = Rig::new();
    rig.add_rule(rig.rule(rig.user));
    let cancel = CancellationToken::new();
    let store = rig.store.clone();
    let engine = Arc::new(rig.engine);
    let mut events = rig.bus.subscribe();
    let task = tokio::spawn(engine.run(rig.bus.subscribe(), cancel.clone()));
    let item = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id: rig.camera,
        severity: ReviewSeverity::Alert,
        started_at: noon(),
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    rig.bus
        .publish(Event::new(EventPayload::ReviewItem(item.clone())));
    // The item itself, then the notification the engine raised for it.
    assert!(matches!(
        events.next().await.unwrap().payload,
        EventPayload::ReviewItem(_)
    ));
    assert!(matches!(
        events.next().await.unwrap().payload,
        EventPayload::AlertNotification(_)
    ));
    assert_eq!(store.notifications().len(), 1);
    cancel.cancel();
    task.await.unwrap();
}
