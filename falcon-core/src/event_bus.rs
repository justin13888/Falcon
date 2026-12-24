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

use std::collections::{BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::Stream;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

use crate::alerts::AlertNotification;
use crate::ids::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, ReviewItemId, SegmentId,
};
use crate::records::{FaceSightingRow, ReviewItemRow};

/// Body of a single event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    DetectionEvent(DetectionEvent),
    FaceMatchEvent(FaceMatchEvent),
    /// A tracked person's face was seen, or what is known of whose it is
    /// changed (adr/0074).
    FaceSeen(FaceSeenEvent),
    AudioEvent(AudioEvent),
    SegmentWritten(SegmentWrittenEvent),
    CameraStateChanged(CameraStateChangedEvent),
    SystemHealth(SystemHealthEvent),
    /// A review item was written: opened, grown, raised to an alert or
    /// closed (adr/0038). Carries the item's whole state as analysis wrote
    /// it, so the last one seen is the item.
    ReviewItem(ReviewItemRow),
    /// A user was notified (adr/0072). Only that user's streams carry it.
    AlertNotification(AlertNotification),
    /// A full store gave up some of a camera's footage before its recording
    /// settings would have (adr/0066).
    FootageEvicted(FootageEvictedEvent),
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
    pub at: Timestamp,
    pub payload: EventPayload,
}

impl Event {
    /// Mint a fresh envelope: a new `EventId` and `Timestamp::now()`. Use this for
    /// events that have no persisted row to borrow identity from (e.g. the
    /// bus's synthetic `Lagged` marker, camera-state changes, system health).
    #[must_use]
    pub fn new(payload: EventPayload) -> Self {
        Self {
            id: EventId::new(),
            at: Timestamp::now(),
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
    pub fn with_identity(id: EventId, at: Timestamp, payload: EventPayload) -> Self {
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
    /// The review item the detection was reported under (adr/0038).
    /// Defaulted so journal entries written before it read back.
    #[serde(default)]
    pub review_item_id: Option<ReviewItemId>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FaceMatchEvent {
    pub camera_id: CameraId,
    /// Footage this match came from, matching the persisted row. `None`
    /// when the camera was not recording ([`crate::RecordingCursors`]).
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub identity_id: FaceIdentityId,
    pub enrollment_id: FaceEnrollmentId,
    pub identity_name: String,
    pub similarity: f32,
    pub bbox: [f32; 4],
}

/// A [`FaceSightingRow`] as it stands: published when a person's face is
/// first seen and once more if its label is settled. The envelope's id is
/// the event's own, as one sighting may have two.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FaceSeenEvent {
    pub sighting: FaceSightingRow,
    /// The name of a [`FaceLabel::Known`](crate::FaceLabel::Known) one's
    /// person.
    pub identity_name: Option<String>,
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
/// every consumer); `falcon-vision` re-exports it as part of its audio surface,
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
    /// publishes (serde form, event payloads, metric labels).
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

/// The footage of one camera one eviction pass deleted. A pass that takes
/// from several cameras publishes one each, so a subscriber limited to some
/// cameras learns of those alone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FootageEvictedEvent {
    pub camera_id: CameraId,
    /// What ran short.
    pub limit: EvictionLimit,
    pub chunks: u64,
    /// The part of `chunks` that was event footage, taken only once no
    /// other footage was left to take.
    pub event_chunks: u64,
    pub bytes: u64,
    /// Start of the earliest chunk and end of the latest.
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
}

/// Why footage had to go (adr/0066).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EvictionLimit {
    /// A filesystem storage root is running out of space.
    Disk,
    /// Footage is reaching `storage.store_quota_bytes`.
    StoreQuota,
}

impl EvictionLimit {
    /// The name metrics label it with: the serde form.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::StoreQuota => "store_quota",
        }
    }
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

/// Edge-triggered, cause-aggregating health reporter for one named
/// component.
///
/// One `HealthSignal` instance represents ONE component's aggregate state;
/// long-running tasks that can degrade and recover (camera supervisors, the
/// CV pipeline, storage eviction) call [`degrade`](Self::degrade) /
/// [`recover`](Self::recover) freely: a `SystemHealth` event is published
/// only on the aggregate state *transition*, never repeated, so a failure
/// loop firing every iteration produces exactly one `Degraded` event and
/// its eventual recovery exactly one `Up`.
///
/// Internally the signal keeps a **set of active degradation causes**.
/// [`degrade_cause`](Self::degrade_cause) adds a cause and publishes
/// `Degraded` only when the set was empty; [`recover_cause`](Self::recover_cause)
/// removes a cause and publishes `Up` only when the **last** cause clears.
/// Independent writers that genuinely overlap on one component (the CV
/// scheduler's decode-failure and codec-gate paths on `cv:camera:{id}`, the
/// two deferred-write queues on `cv:persistence`) must share one instance
/// (see [`HealthRegistry`]) **and** use distinct cause keys, so one writer's
/// recovery can never mask another's standing degradation. The plain
/// [`degrade`](Self::degrade) / [`recover`](Self::recover) pair is the
/// single-writer convenience over one default cause.
///
/// The pinned component-name convention lives in
/// [core/event-bus](../../docs/core/event-bus.md).
pub struct HealthSignal {
    component: String,
    bus: Arc<dyn EventBus>,
    causes: Mutex<BTreeSet<String>>,
}

/// The cause key behind the single-writer [`HealthSignal::degrade`] /
/// [`HealthSignal::recover`] convenience pair.
const DEFAULT_CAUSE: &str = "default";

impl std::fmt::Debug for HealthSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthSignal")
            .field("component", &self.component)
            .field("causes", &*self.causes())
            .finish_non_exhaustive()
    }
}

impl HealthSignal {
    #[must_use]
    pub fn new(component: impl Into<String>, bus: Arc<dyn EventBus>) -> Self {
        Self {
            component: component.into(),
            bus,
            causes: Mutex::new(BTreeSet::new()),
        }
    }

    #[must_use]
    pub fn component(&self) -> &str {
        &self.component
    }

    #[must_use]
    pub fn is_degraded(&self) -> bool {
        !self.causes().is_empty()
    }

    fn causes(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        // The signal is a plain data holder: no code path can panic while
        // holding the lock, so poisoning is unreachable; recover regardless.
        self.causes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, status: HealthStatus, detail: String) {
        self.bus
            .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                component: self.component.clone(),
                status,
                detail: Some(detail),
            })));
    }

    /// Mark the component degraded (single-writer convenience over the
    /// default cause). Publishes `SystemHealth { Degraded }` only on the
    /// healthy→degraded edge.
    pub fn degrade(&self, detail: impl Into<String>) {
        self.degrade_cause(DEFAULT_CAUSE, detail);
    }

    /// Mark the component healthy again (single-writer convenience over the
    /// default cause). Publishes `SystemHealth { Up }` only if the component
    /// was previously degraded and no other cause is still active.
    pub fn recover(&self, detail: impl Into<String>) {
        self.recover_cause(DEFAULT_CAUSE, detail);
    }

    /// Add `cause` to the component's active degradations. Publishes
    /// `SystemHealth { Degraded }` only on the aggregate healthy→degraded
    /// edge (the set was empty); adding a second cause to an
    /// already-degraded component publishes nothing.
    pub fn degrade_cause(&self, cause: impl Into<String>, detail: impl Into<String>) {
        let newly_degraded = {
            let mut causes = self.causes();
            let was_healthy = causes.is_empty();
            causes.insert(cause.into());
            was_healthy
        };
        if newly_degraded {
            self.publish(HealthStatus::Degraded, detail.into());
        }
    }

    /// Clear `cause` from the component's active degradations. Publishes
    /// `SystemHealth { Up }` only when the **last** cause clears; clearing a
    /// cause that was never set, or one of several active causes, publishes
    /// nothing.
    pub fn recover_cause(&self, cause: impl AsRef<str>, detail: impl Into<String>) {
        let now_healthy = {
            let mut causes = self.causes();
            causes.remove(cause.as_ref()) && causes.is_empty()
        };
        if now_healthy {
            self.publish(HealthStatus::Up, detail.into());
        }
    }
}

/// Deduplicating construction point for [`HealthSignal`]s: one shared
/// instance per component name, process-wide within the registry's scope.
///
/// A `HealthSignal` is edge-triggered per **instance**, so two instances
/// naming the same component desynchronize — one's recovery publishes `Up`
/// while the other still holds a degradation, permanently masking it. Every
/// writer of a shared component must therefore obtain the signal from one
/// registry ([`component`](Self::component) returns the existing instance
/// or creates it) and degrade under its own cause key
/// ([`HealthSignal::degrade_cause`]). Entries live until
/// [`forget`](Self::forget) — component state (the active cause set) must
/// survive between lookups, so callers need not retain the `Arc`; dynamic
/// per-entity components (a removed camera's `cv:camera:{id}`) are dropped
/// by their owner's teardown path calling `forget`.
pub struct HealthRegistry {
    bus: Arc<dyn EventBus>,
    signals: Mutex<HashMap<String, Arc<HealthSignal>>>,
}

impl std::fmt::Debug for HealthRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthRegistry").finish_non_exhaustive()
    }
}

impl HealthRegistry {
    #[must_use]
    pub fn new(bus: Arc<dyn EventBus>) -> Arc<Self> {
        Arc::new(Self {
            bus,
            signals: Mutex::new(HashMap::new()),
        })
    }

    /// The shared [`HealthSignal`] for `component` — the existing instance,
    /// or a fresh healthy one created on first lookup.
    #[must_use]
    pub fn component(&self, component: impl Into<String>) -> Arc<HealthSignal> {
        let component = component.into();
        let mut signals = self.signals.lock().unwrap_or_else(|e| e.into_inner());
        signals
            .entry(component)
            .or_insert_with_key(|name| Arc::new(HealthSignal::new(name.clone(), self.bus.clone())))
            .clone()
    }

    /// Drop `component`'s entry. For dynamic per-entity components whose
    /// entity was removed (a deregistered camera's `cv:camera:{id}`): the
    /// owner recovers its causes first, then forgets, so a later re-add
    /// starts from a fresh, healthy signal.
    pub fn forget(&self, component: &str) {
        self.signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(component);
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
}
