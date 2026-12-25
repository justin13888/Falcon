use std::time::Duration;

use tokio::time::timeout;

use super::*;
use crate::ids::CameraId;
use jiff::Timestamp;

fn detection() -> Event {
    Event::new(EventPayload::DetectionEvent(DetectionEvent {
        camera_id: CameraId::new(),
        recording_id: None,
        segment_id: None,
        label: "person".into(),
        confidence: 0.9,
        bbox: [0.0, 0.0, 1.0, 1.0],
        review_item_id: None,
    }))
}

#[tokio::test]
async fn fan_out_delivers_to_all_subscribers() {
    let bus = BroadcastEventBus::new(16);
    let mut a = bus.subscribe();
    let mut b = bus.subscribe();
    let evt = detection();
    bus.publish(evt.clone());

    let recv_a = timeout(Duration::from_millis(100), a.next())
        .await
        .unwrap()
        .unwrap();
    let recv_b = timeout(Duration::from_millis(100), b.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recv_a, evt);
    assert_eq!(recv_b, evt);
}

#[tokio::test]
async fn publish_without_subscribers_is_a_no_op() {
    let bus = BroadcastEventBus::new(4);
    bus.publish(detection()); // no panic, no error
}

#[tokio::test]
async fn slow_consumer_receives_lag_marker() {
    let bus = BroadcastEventBus::new(2);
    let mut sub = bus.subscribe();
    // Overflow the buffer with 5 events.
    for _ in 0..5 {
        bus.publish(detection());
    }
    // Drain everything available; should see a Lagged marker once.
    let mut payloads = Vec::new();
    while let Ok(Some(evt)) = timeout(Duration::from_millis(50), sub.next()).await {
        payloads.push(evt.payload);
    }
    assert!(
        payloads
            .iter()
            .any(|p| matches!(p, EventPayload::Lagged { .. }))
    );
}

/// Drain every event currently buffered for `sub`, returning payloads.
async fn drain(sub: &mut EventStream) -> Vec<EventPayload> {
    let mut payloads = Vec::new();
    while let Ok(Some(evt)) = timeout(Duration::from_millis(50), sub.next()).await {
        payloads.push(evt.payload);
    }
    payloads
}

#[tokio::test]
async fn health_signal_is_edge_triggered() {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let mut sub = bus.subscribe();
    let signal = HealthSignal::new("cv:persistence", bus.clone());

    // Repeated degrades publish exactly one event.
    signal.degrade("queue overflow");
    signal.degrade("queue overflow again");
    // Recover without a prior degrade publishes nothing further...
    signal.recover("drained");
    // ...but recovering twice is also a single event.
    signal.recover("drained again");
    // A second degrade after recovery is a fresh edge.
    signal.degrade("overflow round two");

    let statuses: Vec<_> = drain(&mut sub)
        .await
        .into_iter()
        .filter_map(|p| match p {
            EventPayload::SystemHealth(h) => Some((h.component, h.status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        vec![
            ("cv:persistence".to_string(), HealthStatus::Degraded),
            ("cv:persistence".to_string(), HealthStatus::Up),
            ("cv:persistence".to_string(), HealthStatus::Degraded),
        ]
    );
    assert!(signal.is_degraded());
}

#[tokio::test]
async fn health_signal_recover_without_degrade_is_silent() {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let mut sub = bus.subscribe();
    let signal = HealthSignal::new("storage:disk", bus.clone());
    signal.recover("noop");
    assert!(drain(&mut sub).await.is_empty());
    assert!(!signal.is_degraded());
}

/// Cause aggregation: with two overlapping writers on one signal, the
/// component publishes one Degraded for the first cause, stays silently
/// degraded while either cause holds, and publishes Up only when the
/// LAST cause clears — one writer's recovery can never mask the other's
/// standing degradation.
#[tokio::test]
async fn health_signal_aggregates_causes() {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let mut sub = bus.subscribe();
    let signal = HealthSignal::new("cv:camera:test", bus.clone());

    signal.degrade_cause("decode", "decode failures"); // Degraded
    signal.degrade_cause("codec", "unsupported codec"); // silent (already degraded)
    signal.recover_cause("codec", "codec supported again"); // silent ("decode" holds)
    assert!(signal.is_degraded());
    signal.recover_cause("decode", "decode recovered"); // Up (last cause)
    assert!(!signal.is_degraded());
    signal.recover_cause("decode", "noop"); // silent (never re-publishes)
    signal.degrade_cause("decode", "failing again"); // fresh edge: Degraded

    let statuses: Vec<_> = drain(&mut sub)
        .await
        .into_iter()
        .filter_map(|p| match p {
            EventPayload::SystemHealth(h) => Some(h.status),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        vec![
            HealthStatus::Degraded,
            HealthStatus::Up,
            HealthStatus::Degraded,
        ]
    );
}

/// The registry hands every caller the SAME instance per component name
/// (the single-construction-point rule) — the cause set survives between
/// lookups even when no caller retains the `Arc` — and `forget` drops
/// the entry so a re-added component starts fresh.
#[tokio::test]
async fn health_registry_dedupes_per_component() {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let registry = HealthRegistry::new(bus.clone());

    let a = registry.component("cv:camera:one");
    let b = registry.component("cv:camera:one");
    assert!(Arc::ptr_eq(&a, &b), "one shared instance per component");
    let other = registry.component("cv:camera:two");
    assert!(!Arc::ptr_eq(&a, &other));

    // Degradation set through one handle is visible through the other,
    // and survives all callers dropping their handles.
    a.degrade_cause("decode", "failing");
    assert!(b.is_degraded());
    drop((a, b));
    assert!(
        registry.component("cv:camera:one").is_degraded(),
        "component state must survive between lookups"
    );

    // Forgotten: the next lookup is a fresh, healthy signal.
    registry.forget("cv:camera:one");
    assert!(!registry.component("cv:camera:one").is_degraded());
}

#[test]
fn event_serde_round_trips() {
    let evt = detection();
    let s = serde_json::to_string(&evt).unwrap();
    let back: Event = serde_json::from_str(&s).unwrap();
    assert_eq!(evt, back);
}

/// The review item and alert notification events journal (adr/0033)
/// under pinned tags and read back whole.
#[test]
fn review_and_alert_events_round_trip_under_pinned_tags() {
    let item = crate::ReviewItemRow {
        id: crate::ReviewItemId::new(),
        camera_id: CameraId::new(),
        severity: crate::ReviewSeverity::Alert,
        started_at: Timestamp::UNIX_EPOCH,
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: vec!["porch".into()],
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    let note = crate::AlertNotification {
        id: crate::AlertNotificationId::new(),
        user_id: crate::UserId::new(),
        rule_id: None,
        trigger: Some(crate::AlertTrigger::ReviewItem),
        camera_id: None,
        review_item_id: None,
        fault_key: None,
        title: "Test".into(),
        body: "body".into(),
        labels: Vec::new(),
        zones: Vec::new(),
        quiet: false,
        test: true,
        created_at: Timestamp::UNIX_EPOCH,
    };
    for (payload, tag) in [
        (EventPayload::ReviewItem(item), "review_item"),
        (EventPayload::AlertNotification(note), "alert_notification"),
    ] {
        let evt = Event::new(payload);
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["payload"]["type"], tag);
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, evt);
    }
}

/// S68: the `audio_event` serde form is external contract
/// (core/event-bus.md payload taxonomy) — internally tagged `type`,
/// snake_case variant name, snake_case `AudioClass`.
#[test]
fn audio_event_serde_form_is_pinned() {
    let evt = Event::new(EventPayload::AudioEvent(AudioEvent {
        camera_id: CameraId::new(),
        recording_id: None,
        segment_id: None,
        class: AudioClass::GlassBreak,
        confidence: 0.9,
    }));
    let v = serde_json::to_value(&evt).unwrap();
    assert_eq!(v["payload"]["type"], "audio_event");
    assert_eq!(v["payload"]["class"], "glass_break");
    let back: Event = serde_json::from_value(v).unwrap();
    assert_eq!(evt, back);
}

/// The `footage_evicted` serde form is external contract, and a limit's
/// metric label is its serde form.
#[test]
fn footage_evicted_serde_form_is_pinned() {
    for (limit, name) in [
        (EvictionLimit::Disk, "disk"),
        (EvictionLimit::StoreQuota, "store_quota"),
    ] {
        let evt = Event::new(EventPayload::FootageEvicted(FootageEvictedEvent {
            camera_id: CameraId::new(),
            limit,
            chunks: 3,
            event_chunks: 1,
            bytes: 300,
            started_at: Timestamp::UNIX_EPOCH,
            ended_at: Timestamp::UNIX_EPOCH,
        }));
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["payload"]["type"], "footage_evicted");
        assert_eq!(v["payload"]["limit"], name);
        assert_eq!(limit.as_str(), name);
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(evt, back);
    }
}

#[test]
fn audio_class_round_trips_and_is_complete() {
    for class in AudioClass::ALL {
        assert_eq!(AudioClass::parse(class.as_str()), Some(class));
    }
    assert_eq!(AudioClass::parse("nope"), None);
    assert_eq!(AudioClass::ALL.len(), 4);
}
