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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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

    #[test]
    fn event_serde_round_trips() {
        let evt = detection();
        let s = serde_json::to_string(&evt).unwrap();
        let back: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(evt, back);
    }
}
