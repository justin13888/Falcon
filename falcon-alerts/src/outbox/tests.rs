#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{
    AlertChannel, AlertChannelId, AlertChannelKind, AlertDelivery, AlertDeliveryId,
    AlertNotification, AlertNotificationId, AlertStore as _, DeliveryState, UserId,
};
use jiff::Timestamp;
use proptest::prelude::*;

use super::*;
use crate::testing::{FakeStore, ScriptedSender, TestClock};

fn start() -> Timestamp {
    "2026-12-07T12:00:00Z".parse().unwrap()
}

/// A store owing one webhook delivery of a rule's notification, due at
/// `start()`.
async fn owing() -> (Arc<FakeStore>, AlertDeliveryId) {
    let store = Arc::new(FakeStore::default());
    let id = owe(&store, false, start()).await;
    (store, id)
}

/// Record in `store` a notification, a test one when `test`, owing one
/// webhook delivery due at `due`.
async fn owe(store: &FakeStore, test: bool, due: Timestamp) -> AlertDeliveryId {
    let user = UserId::new();
    let channel = AlertChannel {
        id: AlertChannelId::new(),
        user_id: user,
        name: "hook".into(),
        kind: AlertChannelKind::Webhook,
        url: "http://example.invalid/".into(),
        secret: Some("k".into()),
        created_at: start(),
    };
    store.channels.lock().unwrap().push(channel.clone());
    let n = AlertNotification {
        id: AlertNotificationId::new(),
        user_id: user,
        rule_id: None,
        trigger: None,
        camera_id: None,
        review_item_id: None,
        fault_key: None,
        title: "t".into(),
        body: "b".into(),
        labels: Vec::new(),
        zones: Vec::new(),
        quiet: false,
        test,
        created_at: due,
    };
    let d = AlertDelivery {
        id: AlertDeliveryId::new(),
        notification_id: n.id,
        channel_id: channel.id,
        state: DeliveryState::Pending,
        attempts: 0,
        next_attempt_at: due,
        last_error: None,
        created_at: due,
        delivered_at: None,
    };
    store
        .record_notification(&n, std::slice::from_ref(&d))
        .await
        .unwrap();
    d.id
}

fn worker(
    store: &Arc<FakeStore>,
    sender: &Arc<ScriptedSender>,
    clock: &Arc<TestClock>,
) -> OutboxWorker {
    OutboxWorker::new(
        store.clone(),
        sender.clone(),
        clock.clone(),
        Arc::new(Notify::new()),
    )
}

#[test]
fn the_backoff_doubles_from_ten_seconds_up_to_an_hour() {
    let secs: Vec<_> = (1..MAX_ATTEMPTS)
        .map(|n| retry_delay(n).unwrap().as_secs())
        .collect();
    assert_eq!(secs, [10, 20, 40, 80, 160, 320, 640, 1280, 2560]);
    assert_eq!(retry_delay(MAX_ATTEMPTS), None);
    assert_eq!(retry_delay(0), None);
}

proptest! {
    #[test]
    fn the_backoff_never_shrinks_and_never_exceeds_the_cap(n in 1u32..MAX_ATTEMPTS - 1) {
        let (a, b) = (retry_delay(n).unwrap(), retry_delay(n + 1).unwrap());
        prop_assert!(a <= b && b <= MAX_RETRY && a >= FIRST_RETRY);
    }
}

/// A failing delivery is retried at its backoff, not before, and settles
/// once the receiver takes it.
#[tokio::test]
async fn a_failure_is_retried_after_its_backoff_until_delivered() {
    let (store, id) = owing().await;
    let sender = Arc::new(ScriptedSender::answering([
        Outcome::Retry("HTTP 503".into()),
        Outcome::Retry("HTTP 503".into()),
    ]));
    let clock = Arc::new(TestClock::at(start()));
    let w = worker(&store, &sender, &clock);

    assert_eq!(w.drain_once().await.unwrap(), 1);
    let d = store.delivery(id);
    assert_eq!((d.state, d.attempts), (DeliveryState::Pending, 1));
    assert_eq!(d.next_attempt_at, start() + SignedDuration::from_secs(10));
    assert_eq!(d.last_error.as_deref(), Some("HTTP 503"));

    clock.advance(SignedDuration::from_secs(9));
    assert_eq!(w.drain_once().await.unwrap(), 0);
    clock.advance(SignedDuration::from_secs(1));
    assert_eq!(w.drain_once().await.unwrap(), 1);
    assert_eq!(
        store.delivery(id).next_attempt_at,
        clock.now() + SignedDuration::from_secs(20)
    );

    clock.advance(SignedDuration::from_secs(20));
    w.drain_once().await.unwrap();
    let d = store.delivery(id);
    assert_eq!((d.state, d.attempts), (DeliveryState::Delivered, 3));
    assert_eq!((d.delivered_at, d.last_error), (Some(clock.now()), None));
    assert_eq!(sender.calls(), 3);
}

/// A refusal fails the delivery at once.
#[tokio::test]
async fn a_refusal_is_final() {
    let (store, id) = owing().await;
    let sender = Arc::new(ScriptedSender::answering([Outcome::Reject(
        "HTTP 410".into(),
    )]));
    let clock = Arc::new(TestClock::at(start()));
    let w = worker(&store, &sender, &clock);
    w.drain_once().await.unwrap();
    let d = store.delivery(id);
    assert_eq!((d.state, d.attempts), (DeliveryState::Failed, 1));
    clock.advance(SignedDuration::from_hours(5));
    assert_eq!(w.drain_once().await.unwrap(), 0);
}

/// Out of attempts, a delivery fails for good.
/// A browser that unsubscribed is not tried again, now or for the next
/// alert.
#[tokio::test]
async fn an_ended_subscription_takes_its_channel_along() {
    let (store, _) = owing().await;
    let sender = Arc::new(ScriptedSender::answering([Outcome::Gone]));
    let worker = worker(&store, &sender, &Arc::new(TestClock::at(start())));
    assert_eq!(worker.drain_once().await.unwrap(), 1);
    assert!(store.channels.lock().unwrap().is_empty());
    assert_eq!(worker.drain_once().await.unwrap(), 0);
}

#[tokio::test]
async fn attempts_run_out() {
    let (store, id) = owing().await;
    let sender = Arc::new(ScriptedSender::answering(
        (0..MAX_ATTEMPTS).map(|_| Outcome::Retry("timeout".into())),
    ));
    let clock = Arc::new(TestClock::at(start()));
    let w = worker(&store, &sender, &clock);
    for _ in 0..MAX_ATTEMPTS {
        clock.advance(MAX_RETRY);
        assert_eq!(w.drain_once().await.unwrap(), 1);
    }
    let d = store.delivery(id);
    assert_eq!((d.state, d.attempts), (DeliveryState::Failed, MAX_ATTEMPTS));
    assert_eq!(sender.calls(), MAX_ATTEMPTS as usize);
}

/// A test notification checks reachability now: a delivery of one that
/// fails is not retried, so tests never pile up retries in the outbox.
#[tokio::test]
async fn a_test_delivery_gets_one_attempt() {
    let store = Arc::new(FakeStore::default());
    let id = owe(&store, true, start()).await;
    let sender = Arc::new(ScriptedSender::answering([Outcome::Retry(
        "timeout".into(),
    )]));
    let clock = Arc::new(TestClock::at(start()));
    let w = worker(&store, &sender, &clock);
    assert_eq!(w.drain_once().await.unwrap(), 1);
    let d = store.delivery(id);
    assert_eq!((d.state, d.attempts), (DeliveryState::Failed, 1));
    assert_eq!(d.last_error.as_deref(), Some("timeout"));
    clock.advance(MAX_RETRY);
    assert_eq!(w.drain_once().await.unwrap(), 0);
}

/// Deliveries of rules' notifications are read before any test delivery,
/// however long the tests have been due, so a flood of tests cannot hold
/// the outbox ahead of a real alert.
#[tokio::test]
async fn rule_deliveries_are_read_before_test_deliveries() {
    let store = Arc::new(FakeStore::default());
    let mut tests = Vec::new();
    for second in 0..BATCH {
        tests.push(
            owe(
                &store,
                true,
                start() + SignedDuration::from_secs(i64::from(second)),
            )
            .await,
        );
    }
    let real = owe(&store, false, start() + SignedDuration::from_hours(1)).await;
    let due = store
        .due(start() + SignedDuration::from_hours(2), BATCH)
        .await
        .unwrap();
    assert_eq!(due.len(), BATCH as usize);
    assert_eq!(due[0].delivery.id, real);
    let rest: Vec<_> = due[1..].iter().map(|d| d.delivery.id).collect();
    assert_eq!(rest, tests[..BATCH as usize - 1]);
}

/// Two workers that read the same delivery due attempt it once.
#[tokio::test]
async fn concurrent_workers_attempt_a_delivery_once() {
    let (store, id) = owing().await;
    let sender = Arc::new(ScriptedSender::default());
    let clock = Arc::new(TestClock::at(start()));
    let (a, b) = (
        worker(&store, &sender, &clock),
        worker(&store, &sender, &clock),
    );
    // Both read it due before either attempts it.
    let seen_by_a = store.due(start(), BATCH).await.unwrap();
    let seen_by_b = store.due(start(), BATCH).await.unwrap();
    assert_eq!((seen_by_a.len(), seen_by_b.len()), (1, 1));
    let (ra, rb) = tokio::join!(a.attempt(&seen_by_a[0]), b.attempt(&seen_by_b[0]));
    ra.unwrap();
    rb.unwrap();
    assert_eq!(sender.calls(), 1);
    assert_eq!(store.delivery(id).state, DeliveryState::Delivered);
}

/// The run loop sends what it is woken for and prunes old notifications.
#[tokio::test(start_paused = true)]
async fn the_run_loop_drains_and_prunes() {
    let (store, id) = owing().await;
    let sender = Arc::new(ScriptedSender::default());
    // Far enough on that the owed notification is past retention.
    let clock = Arc::new(TestClock::at(
        start() + RETENTION + SignedDuration::from_secs(1),
    ));
    let cancel = CancellationToken::new();
    let task = tokio::spawn(worker(&store, &sender, &clock).run(cancel.clone()));
    // The first pass sends it; the first prune tick, which is immediate,
    // then removes it. Paused time runs the loop until it next waits.
    tokio::time::sleep(POLL).await;
    assert_eq!(sender.calls.lock().unwrap().clone(), vec![id]);
    assert!(store.notifications().is_empty() && store.deliveries().is_empty());
    cancel.cancel();
    task.await.unwrap();
}
