//! What travels on the bus.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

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
