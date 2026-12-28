//! Alerting end to end over the real repositories (adr/0072): a review
//! item matched by a rule, or a camera that goes and returns, becomes a
//! notification on the bus and two deliveries, a signed webhook to a fake receiver and a UnifiedPush
//! message to a fake ntfy, the latter retried after its distributor fails
//! once.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use falcon_alerts::{
    AlertEngine, FaultMonitor, HttpSender, OutboxWorker, PublishingReviewSink, PushPayload,
    SIGNATURE_HEADER, WebhookPayload, verify,
};
use falcon_core::{
    AlertChannel, AlertChannelId, AlertChannelKind, AlertNotification, AlertNotifier as _,
    AlertRule, AlertRuleId, AlertTrigger, ArmingMode, ArmingState, BroadcastEventBus,
    CameraDelivery, CameraId, CameraState, CameraWatch, Clock, DeliveryState, EventBus,
    EventPayload, ReviewItemId, ReviewItemRow, ReviewSeverity, ReviewSink as _, UserId,
};
use falcon_db::{Camera, Pool, Repositories, Role, User};
use jiff::{SignedDuration, Timestamp};
use tokio::sync::Notify;
use tokio_stream::StreamExt as _;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct TestClock(Mutex<Timestamp>);

#[async_trait]
impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// A camera whose last frame came at an instant the test sets.
struct TestCamera {
    camera_id: CameraId,
    last_frame: Mutex<Timestamp>,
    clock: Arc<TestClock>,
}

impl CameraWatch for TestCamera {
    fn deliveries(&self) -> Vec<CameraDelivery> {
        let last_frame = *self.last_frame.lock().unwrap();
        vec![CameraDelivery {
            camera_id: self.camera_id,
            running_for: Duration::from_secs(3_600),
            last_frame_ago: Some(
                self.clock
                    .now()
                    .duration_since(last_frame)
                    .try_into()
                    .unwrap(),
            ),
            last_footage_ago: None,
        }]
    }
}

/// Second-precision, as the database stores it.
fn now() -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second()).unwrap()
}

#[tokio::test]
async fn a_review_item_reaches_a_webhook_and_a_unified_push_distributor() {
    let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
    let start = now();
    let clock = Arc::new(TestClock(Mutex::new(start)));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let wake = Arc::new(Notify::new());

    // A viewer granted the porch camera, with a rule for people on it.
    let camera = Camera {
        id: CameraId::new(),
        name: "Porch".into(),
        url: "synthetic://porch".into(),
        transport: "tcp".into(),
        state: CameraState::Disabled,
        state_detail: None,
        created_at: start,
        updated_at: start,
    };
    repos.cameras.create(&camera).await.unwrap();
    let user = User {
        id: UserId::new(),
        username: "vic".into(),
        display_name: None,
        password_hash: None,
        role: Role::Viewer,
        all_cameras: false,
        disabled: false,
        oidc: None,
        created_at: start,
        updated_at: start,
    };
    repos.users.create(&user).await.unwrap();
    repos.grants.replace(user.id, &[camera.id]).await.unwrap();
    repos
        .alert_rules
        .create(&AlertRule {
            id: AlertRuleId::new(),
            user_id: user.id,
            name: "People".into(),
            enabled: true,
            triggers: vec![
                AlertTrigger::ReviewItem,
                AlertTrigger::CameraOffline,
                AlertTrigger::CameraOnline,
            ],
            cameras: vec![camera.id],
            camera_groups: Vec::new(),
            labels: vec!["person".into()],
            zones: Vec::new(),
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Away],
            faults_follow_arming: false,
            camera_offline_seconds: 30,
            replication_lag_seconds: 3_600,
            cooldown_seconds: 300,
            quiet_hours: None,
            created_at: start,
            updated_at: start,
        })
        .await
        .unwrap();

    let receiver = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/falcon"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&receiver)
        .await;
    let ntfy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upPhone"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&ntfy)
        .await;
    Mock::given(method("POST"))
        .and(path("/upPhone"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&ntfy)
        .await;
    let secret = "whsec_test";
    for (kind, url, secret) in [
        (
            AlertChannelKind::Webhook,
            format!("{}/falcon", receiver.uri()),
            Some(secret.to_owned()),
        ),
        (
            AlertChannelKind::UnifiedPush,
            format!("{}/upPhone", ntfy.uri()),
            None,
        ),
    ] {
        repos
            .alert_channels
            .create(&AlertChannel {
                id: AlertChannelId::new(),
                user_id: user.id,
                name: kind.as_str().into(),
                kind,
                url,
                secret,
                created_at: start,
            })
            .await
            .unwrap();
    }

    let store = Arc::new(repos.clone());
    let engine = Arc::new(AlertEngine::new(
        store.clone(),
        bus.clone(),
        clock.clone(),
        wake.clone(),
    ));
    let outbox = OutboxWorker::new(
        store.clone(),
        Arc::new(HttpSender::new().unwrap()),
        clock.clone(),
        wake,
    );

    // Analysis writes the item through the publishing sink; the engine
    // reads it off the bus.
    let mut events = bus.subscribe();
    let sink = PublishingReviewSink::new(store.clone(), bus.clone());
    let item = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id: camera.id,
        severity: ReviewSeverity::Alert,
        started_at: start,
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
    sink.upsert_review_item(&item).await.unwrap();
    let EventPayload::ReviewItem(published) = events.next().await.unwrap().payload else {
        panic!("expected the review item");
    };
    assert_eq!(
        repos.reviews.get(item.id).await.unwrap(),
        Some(published.clone())
    );
    let raised = engine.review_item(&published).await.unwrap();
    assert_eq!(raised.len(), 1);
    let notification = &raised[0];
    assert_eq!(notification.title, "Person at Porch");
    let EventPayload::AlertNotification(streamed) = events.next().await.unwrap().payload else {
        panic!("expected the notification");
    };
    assert_eq!(&streamed, notification);
    // Written again (it grew), the same item tells the user nothing new.
    assert!(engine.review_item(&published).await.unwrap().is_empty());

    // First pass: the webhook lands, the distributor fails.
    assert_eq!(outbox.drain_once().await.unwrap(), 2);
    let webhook = &receiver.received_requests().await.unwrap()[0];
    let payload: WebhookPayload = serde_json::from_slice(&webhook.body).unwrap();
    assert_eq!(&payload.notification, notification);
    let signature = webhook.headers[SIGNATURE_HEADER].to_str().unwrap();
    assert_eq!(
        verify(
            secret.as_bytes(),
            signature,
            &webhook.body,
            start.as_second(),
            300
        ),
        Ok(())
    );
    let deliveries = repos
        .alert_notifications
        .deliveries(notification.id)
        .await
        .unwrap();
    let states: Vec<_> = deliveries.iter().map(|d| (d.state, d.attempts)).collect();
    assert!(states.contains(&(DeliveryState::Delivered, 1)));
    assert!(states.contains(&(DeliveryState::Pending, 1)));

    // Ten seconds on, the retry reaches the phone's distributor.
    *clock.0.lock().unwrap() = start + SignedDuration::from_secs(10);
    assert_eq!(outbox.drain_once().await.unwrap(), 1);
    let pushes = ntfy.received_requests().await.unwrap();
    assert_eq!(pushes.len(), 2);
    let push: PushPayload = serde_json::from_slice(&pushes[1].body).unwrap();
    assert_eq!(push, PushPayload::from(notification));
    let deliveries = repos
        .alert_notifications
        .deliveries(notification.id)
        .await
        .unwrap();
    assert!(
        deliveries
            .iter()
            .all(|d| d.state == DeliveryState::Delivered)
    );

    // A test notification goes the same way, to both.
    let test = engine.send_test(user.id).await.unwrap();
    assert!(test.test);
    assert_eq!(outbox.drain_once().await.unwrap(), 2);
    assert_eq!(receiver.received_requests().await.unwrap().len(), 2);
    assert_eq!(ntfy.received_requests().await.unwrap().len(), 3);

    // The camera stops, seconds after the item and with the household
    // disarmed: one offline alert, and one online alert on its return, by
    // the same ways.
    repos
        .arming
        .set(&ArmingState {
            mode: ArmingMode::Off,
            set_at: start,
            ..ArmingState::default()
        })
        .await
        .unwrap();
    let porch = Arc::new(TestCamera {
        camera_id: camera.id,
        last_frame: Mutex::new(clock.now()),
        clock: clock.clone(),
    });
    let monitor = FaultMonitor::new(engine.clone(), porch.clone(), clock.clone());
    let mut told = Vec::new();
    for second in 0..60 {
        *clock.0.lock().unwrap() = start + SignedDuration::from_secs(10 + second);
        if second >= 45 {
            *porch.last_frame.lock().unwrap() = clock.now();
        }
        for notification in monitor.check().await {
            told.push((second, notification));
        }
    }
    let when: Vec<_> = told.iter().map(|(s, n)| (*s, n.trigger)).collect();
    assert_eq!(
        when,
        [
            (30, Some(AlertTrigger::CameraOffline)),
            (45, Some(AlertTrigger::CameraOnline))
        ]
    );
    assert_eq!(outbox.drain_once().await.unwrap(), 4);
    let hooks = receiver.received_requests().await.unwrap();
    let sent: Vec<AlertNotification> = hooks[2..]
        .iter()
        .map(|r| {
            serde_json::from_slice::<WebhookPayload>(&r.body)
                .unwrap()
                .notification
        })
        .collect();
    assert_eq!(sent.len(), 2);
    assert!(told.iter().all(|(_, n)| sent.contains(n)));
    assert_eq!(ntfy.received_requests().await.unwrap().len(), 5);
    let stored = repos
        .alert_notifications
        .list_for_user(user.id, 10, 0)
        .await
        .unwrap();
    assert!(told.iter().all(|(_, n)| stored.contains(n)));
}
