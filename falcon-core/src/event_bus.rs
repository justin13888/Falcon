//! In-process event bus.
//!
//! Producers publish typed [`Event`]s; consumers subscribe and receive a
//! [`tokio_stream::Stream`] of events. Events are broadcast (every active
//! subscriber sees every event) and bounded (slow consumers drop messages,
//! reported via a `Lagged` event).
//!
//! The [`EventBus`] trait exists so the rest of the system depends on a
//! mockable abstraction rather than the concrete `tokio::sync::broadcast`
//! type. In production we use [`BroadcastEventBus`].

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

use crate::ids::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};

/// Body of a single event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    DetectionEvent(DetectionEvent),
    FaceMatchEvent(FaceMatchEvent),
    AudioEvent(AudioEvent),
    SegmentWritten(SegmentWrittenEvent),
    CameraStateChanged(CameraStateChangedEvent),
    SystemHealth(SystemHealthEvent),
    /// Emitted by the bus itself when a subscriber falls behind. The `lost`
    /// count is the number of dropped events for that subscriber.
    Lagged {
        lost: u64,
    },
}

/// Envelope shared by all events: timestamp + monotonic ID. Useful for
/// downstream UIs that want to dedupe / order events without inspecting the
/// payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub id: EventId,
    pub at: DateTime<Utc>,
    pub payload: EventPayload,
}

impl Event {
    /// Mint a fresh envelope: a new `EventId` and `Utc::now()`. Use this for
    /// events that have no persisted row to borrow identity from (e.g. the
    /// bus's synthetic `Lagged` marker, camera-state changes, system health).
    #[must_use]
    pub fn new(payload: EventPayload) -> Self {
        Self {
            id: EventId::new(),
            at: Utc::now(),
            payload,
        }
    }

    /// Wrap a payload in an envelope carrying an already-persisted row's
    /// identity. Producers that write a durable row first (detection events,
    /// face matches) publish with `Event::with_identity(row.id, row.occurred_at,
    /// payload)` so a subscriber's `Event.id` is the same id the row has in the
    /// database — letting clients correlate a live event with its row (e.g.
    /// `acknowledgeDetection`). See [api/graphql](../../docs/api/graphql.md).
    #[must_use]
    pub fn with_identity(id: EventId, at: DateTime<Utc>, payload: EventPayload) -> Self {
        Self { id, at, payload }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DetectionEvent {
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub label: String,
    pub confidence: f32,
    /// (x_min, y_min, x_max, y_max) in original frame coordinates.
    pub bbox: [f32; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FaceMatchEvent {
    pub camera_id: CameraId,
    pub identity_id: FaceIdentityId,
    pub enrollment_id: FaceEnrollmentId,
    pub identity_name: String,
    pub similarity: f32,
    pub bbox: [f32; 4],
}

/// A classified sound event ([cv/audio](../../docs/cv/audio.md)). Published
/// **after** the `audio_events` row insert with `Event::with_identity`, the
/// same durable-effects-first ordering `detection_event` follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioEvent {
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub class: AudioClass,
    pub confidence: f32,
}

/// Falcon's pinned sound-event taxonomy ([cv/audio](../../docs/cv/audio.md)
/// "Class taxonomy"): four classes, stable as an API contract — they appear
/// in `audio_events.label`, in GraphQL filters, and on the bus. The enum is
/// canonical here (the bus payload carries it and `falcon-core` sits below
/// every consumer); `falcon-cv` re-exports it as part of its audio surface,
/// mirroring how `CameraState` is the one camera-lifecycle enum.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AudioClass {
    /// Impulsive high-energy transient — bang, impact, gunshot-like.
    SharpSound,
    /// Alarm, siren, smoke detector, car alarm.
    Alarm,
    /// Breaking glass, shatter.
    GlassBreak,
    /// Human speech present (presence only — no transcription, no speaker
    /// identification; cv/audio.md D6).
    Speech,
}

impl AudioClass {
    /// Every pinned class, in declaration order.
    pub const ALL: [Self; 4] = [
        Self::SharpSound,
        Self::Alarm,
        Self::GlassBreak,
        Self::Speech,
    ];

    /// The snake_case name that persists (`audio_events.label`) and
    /// publishes (serde form, MQTT payloads, metric labels).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharpSound => "sharp_sound",
            Self::Alarm => "alarm",
            Self::GlassBreak => "glass_break",
            Self::Speech => "speech",
        }
    }

    /// Parse the pinned snake_case name; `None` for anything else (enum
    /// validity lives in Rust, not `CHECK` constraints — db/schema.md D5).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "sharp_sound" => Self::SharpSound,
            "alarm" => Self::Alarm,
            "glass_break" => Self::GlassBreak,
            "speech" => Self::Speech,
            _ => return None,
        })
    }
}

impl std::fmt::Display for AudioClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SegmentWrittenEvent {
    pub camera_id: CameraId,
    pub recording_id: RecordingId,
    pub segment_id: SegmentId,
    pub sequence: u64,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub storage_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CameraStateChangedEvent {
    pub camera_id: CameraId,
    pub state: CameraState,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraState {
    Connecting,
    Healthy,
    Degraded,
    Unhealthy,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemHealthEvent {
    pub component: String,
    pub status: HealthStatus,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Up,
    Degraded,
    Down,
}

/// Boxed dynamically-typed event stream returned by [`EventBus::subscribe`].
pub type EventStream = Pin<Box<dyn Stream<Item = Event> + Send + 'static>>;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EventBus: Send + Sync + 'static {
    /// Publish an event. Errors only when no subscribers remain AND no
    /// downstream cares -- we treat `broadcast::error::SendError` as soft,
    /// because events are typically optional.
    fn publish(&self, event: Event);

    /// Subscribe to all events. Lagging subscribers receive a
    /// `EventPayload::Lagged { lost }` event instead of being dropped.
    fn subscribe(&self) -> EventStream;
}

/// `tokio::sync::broadcast`-backed event bus.
#[derive(Debug, Clone)]
pub struct BroadcastEventBus {
    sender: broadcast::Sender<Event>,
}

impl BroadcastEventBus {
    /// `capacity` is the per-subscriber backlog. A reasonable default for
    /// production is 1024.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self { sender }
    }

    /// Convenience constructor returning an `Arc<dyn EventBus>`.
    #[must_use]
    pub fn shared(capacity: usize) -> Arc<dyn EventBus> {
        Arc::new(Self::new(capacity))
    }
}

impl Default for BroadcastEventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

#[async_trait]
impl EventBus for BroadcastEventBus {
    fn publish(&self, event: Event) {
        // SendError just means there are no subscribers; that's expected
        // (e.g., during startup or in unit tests).
        let _ = self.sender.send(event);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_event_bus_receivers").set(self.sender.receiver_count() as f64);
    }

    fn subscribe(&self) -> EventStream {
        let rx = self.sender.subscribe();
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_event_bus_receivers").set(self.sender.receiver_count() as f64);
        let stream = BroadcastStream::new(rx).filter_map(|res| match res {
            Ok(event) => Some(event),
            Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                // A lag is silent data loss for this subscriber; count every
                // lost event so operators can size the bus capacity
                // ([core/observability] catalog).
                metrics::counter!("falcon_event_bus_lagged_events_total").increment(n);
                Some(Event::new(EventPayload::Lagged { lost: n }))
            }
        });
        Box::pin(stream)
    }
}

/// Edge-triggered health reporter for one named component.
///
/// Long-running tasks that can degrade and recover (camera supervisors, the
/// CV pipeline, storage eviction) hold one `HealthSignal` per component and
/// call [`degrade`](Self::degrade) / [`recover`](Self::recover) freely: a
/// `SystemHealth` event is published only on the state *transition*, never
/// repeated, so a failure loop firing every iteration produces exactly one
/// `Degraded` event and its eventual recovery exactly one `Up`.
///
/// The pinned component-name convention lives in
/// [core/event-bus](../../docs/core/event-bus.md).
pub struct HealthSignal {
    component: String,
    bus: Arc<dyn EventBus>,
    degraded: AtomicBool,
}

impl std::fmt::Debug for HealthSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthSignal")
            .field("component", &self.component)
            .field("degraded", &self.degraded.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HealthSignal {
    #[must_use]
    pub fn new(component: impl Into<String>, bus: Arc<dyn EventBus>) -> Self {
        Self {
            component: component.into(),
            bus,
            degraded: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn component(&self) -> &str {
        &self.component
    }

    #[must_use]
    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    /// Mark the component degraded. Publishes `SystemHealth { Degraded }`
    /// only on the healthy→degraded edge.
    pub fn degrade(&self, detail: impl Into<String>) {
        if !self.degraded.swap(true, Ordering::Relaxed) {
            self.bus
                .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                    component: self.component.clone(),
                    status: HealthStatus::Degraded,
                    detail: Some(detail.into()),
                })));
        }
    }

    /// Mark the component healthy again. Publishes `SystemHealth { Up }`
    /// only if the component was previously degraded.
    pub fn recover(&self, detail: impl Into<String>) {
        if self.degraded.swap(false, Ordering::Relaxed) {
            self.bus
                .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                    component: self.component.clone(),
                    status: HealthStatus::Up,
                    detail: Some(detail.into()),
                })));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;
    use tokio_stream::StreamExt as _;

    use super::*;

    fn detection() -> Event {
        Event::new(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: CameraId::new(),
            recording_id: None,
            segment_id: None,
            label: "person".into(),
            confidence: 0.9,
            bbox: [0.0, 0.0, 1.0, 1.0],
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

    #[test]
    fn event_serde_round_trips() {
        let evt = detection();
        let s = serde_json::to_string(&evt).unwrap();
        let back: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(evt, back);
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

    #[test]
    fn audio_class_round_trips_and_is_complete() {
        for class in AudioClass::ALL {
            assert_eq!(AudioClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(AudioClass::parse("nope"), None);
        assert_eq!(AudioClass::ALL.len(), 4);
    }
}
