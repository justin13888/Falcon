//! Detections, sound events, and the domain events the event stream carries.

use falcon_core::{EventId, EventPayload};
use falcon_db::{AudioEventRow, DetectionEventRow, SystemEventRow, SystemEventSeverity};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::alerts::AlertNotification;
use super::cameras::CameraState;
use super::faces::{FaceMatch, FaceSighting};
use super::review::ReviewItem;
use super::system::HealthStatus;

/// An object the detector found in a camera's frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct DetectionEvent {
    /// The same id the stored row has, so a live event can be acknowledged.
    pub id: Uuid,
    pub camera_id: Uuid,
    /// The footage it came from; absent when the camera was not recording.
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    /// `[x_min, y_min, x_max, y_max]` in source-frame pixels.
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<Timestamp>,
    /// The review item it was reported under (adr/0038), when one grouped
    /// it.
    pub review_item_id: Option<Uuid>,
    /// The text of the licence plate that was read (adr/0080), `A` to `Z`
    /// and `0` to `9`, on a detection labelled `license_plate` and no other.
    /// Such a detection is deleted with the footage it was read from. The
    /// event stream leaves the text out, because its journal is not: read
    /// it from `GET /api/detections`.
    pub plate: Option<String>,
}

impl From<DetectionEventRow> for DetectionEvent {
    fn from(r: DetectionEventRow) -> Self {
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            recording_id: r.recording_id.map(|id| id.as_uuid()),
            segment_id: r.segment_id.map(|id| id.as_uuid()),
            occurred_at: r.occurred_at,
            label: r.label,
            confidence: r.confidence,
            bbox: r.bbox,
            acknowledged_at: r.acknowledged_at,
            review_item_id: r.review_item_id.map(|id| id.as_uuid()),
            plate: r.plate,
        }
    }
}

/// A classified sound: `sharp_sound`, `alarm`, `glass_break` or `speech`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct AudioEvent {
    /// The same id the stored row has, so a live event can be acknowledged.
    pub id: Uuid,
    pub camera_id: Uuid,
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    pub acknowledged_at: Option<Timestamp>,
}

impl From<AudioEventRow> for AudioEvent {
    fn from(r: AudioEventRow) -> Self {
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            recording_id: r.recording_id.map(|id| id.as_uuid()),
            segment_id: r.segment_id.map(|id| id.as_uuid()),
            occurred_at: r.occurred_at,
            label: r.label,
            confidence: r.confidence,
            acknowledged_at: r.acknowledged_at,
        }
    }
}

/// A camera moved between connection states.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraStateChange {
    pub camera_id: Uuid,
    pub state: CameraState,
    pub detail: Option<String>,
    pub at: Timestamp,
}

/// A recorded segment was written to storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct SegmentWritten {
    pub camera_id: Uuid,
    pub recording_id: Uuid,
    pub segment_id: Uuid,
    pub sequence: u64,
    pub duration_seconds: f64,
    pub size_bytes: u64,
}

/// A component's health changed, or an operational message was recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct SystemHealth {
    pub component: String,
    pub status: HealthStatus,
    pub detail: Option<String>,
    pub recorded_at: Timestamp,
}

impl From<SystemEventRow> for SystemHealth {
    fn from(r: SystemEventRow) -> Self {
        Self {
            component: r.component,
            status: match r.severity {
                SystemEventSeverity::Info => HealthStatus::Up,
                SystemEventSeverity::Warn => HealthStatus::Degraded,
                SystemEventSeverity::Error => HealthStatus::Down,
            },
            detail: Some(r.message),
            recorded_at: r.occurred_at,
        }
    }
}

/// Footage of a camera deleted before its recording settings would have,
/// because its store was filling up (adr/0066).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct FootageEvicted {
    pub camera_id: Uuid,
    /// What ran short.
    pub limit: EvictionLimit,
    /// Chunks deleted, each about a minute of footage.
    pub chunks: u64,
    /// The part of `chunks` that was event footage, taken only once no
    /// other footage was left to take.
    pub event_chunks: u64,
    pub bytes: u64,
    /// Start of the earliest chunk.
    pub started_at: Timestamp,
    /// End of the latest chunk. Footage between the two may remain.
    pub ended_at: Timestamp,
    pub at: Timestamp,
}

/// Why footage was evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum EvictionLimit {
    /// A disk footage is stored on is running out of space.
    Disk,
    /// Footage is reaching `storage.store_quota_bytes`.
    StoreQuota,
}

impl From<falcon_core::EvictionLimit> for EvictionLimit {
    fn from(l: falcon_core::EvictionLimit) -> Self {
        match l {
            falcon_core::EvictionLimit::Disk => Self::Disk,
            falcon_core::EvictionLimit::StoreQuota => Self::StoreQuota,
        }
    }
}

/// One event on `GET /api/events/stream`. `kind` is also the SSE `event`
/// name, so a browser listener and a client parsing the data agree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamEvent {
    Detection {
        #[serde(flatten)]
        event: DetectionEvent,
    },
    Audio {
        #[serde(flatten)]
        event: AudioEvent,
    },
    FaceMatch {
        #[serde(flatten)]
        event: FaceMatch,
    },
    CameraState {
        #[serde(flatten)]
        event: CameraStateChange,
    },
    SegmentWritten {
        #[serde(flatten)]
        event: SegmentWritten,
    },
    SystemHealth {
        #[serde(flatten)]
        event: SystemHealth,
    },
    /// A review item opened or changed (adr/0038).
    ReviewItem {
        #[serde(flatten)]
        event: ReviewItem,
    },
    /// A notification for the caller (adr/0072). Every other user's is
    /// withheld.
    Alert {
        #[serde(flatten)]
        event: AlertNotification,
    },
    /// A full store gave up some of a camera's footage early (adr/0066).
    FootageEvicted {
        #[serde(flatten)]
        event: FootageEvicted,
    },
    /// A person's face was first seen, or its label was settled (adr/0074).
    /// The sighting's id tells the two apart from another person's.
    FaceSeen {
        #[serde(flatten)]
        event: FaceSighting,
    },
}

impl StreamEvent {
    /// The SSE `event` name: the same spelling as the `kind` tag.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Detection { .. } => "detection",
            Self::Audio { .. } => "audio",
            Self::FaceMatch { .. } => "face_match",
            Self::CameraState { .. } => "camera_state",
            Self::SegmentWritten { .. } => "segment_written",
            Self::SystemHealth { .. } => "system_health",
            Self::ReviewItem { .. } => "review_item",
            Self::Alert { .. } => "alert",
            Self::FootageEvicted { .. } => "footage_evicted",
            Self::FaceSeen { .. } => "face_seen",
        }
    }

    /// The user the event is for, when it is for one user only.
    #[must_use]
    pub fn user_id(&self) -> Option<Uuid> {
        match self {
            Self::Alert { event } => Some(event.user_id),
            _ => None,
        }
    }

    /// The camera the event concerns, when it concerns one.
    #[must_use]
    pub fn camera_id(&self) -> Option<Uuid> {
        match self {
            Self::Detection { event } => Some(event.camera_id),
            Self::Audio { event } => Some(event.camera_id),
            Self::FaceMatch { event } => Some(event.camera_id),
            Self::CameraState { event } => Some(event.camera_id),
            Self::SegmentWritten { event } => Some(event.camera_id),
            Self::ReviewItem { event } => Some(event.camera_id),
            Self::Alert { event } => event.camera_id,
            Self::FootageEvicted { event } => Some(event.camera_id),
            Self::FaceSeen { event } => Some(event.camera_id),
            Self::SystemHealth { .. } => None,
        }
    }

    /// Present a bus event. The bus's own `Lagged` marker has no wire form.
    #[must_use]
    pub fn from_bus(event: falcon_core::Event) -> Option<Self> {
        let falcon_core::Event { id, at, payload } = event;
        Some(match payload {
            EventPayload::DetectionEvent(d) => Self::Detection {
                event: detection(id, at, d),
            },
            EventPayload::AudioEvent(a) => Self::Audio {
                event: AudioEvent {
                    id: id.as_uuid(),
                    camera_id: a.camera_id.as_uuid(),
                    recording_id: a.recording_id.map(|r| r.as_uuid()),
                    segment_id: a.segment_id.map(|s| s.as_uuid()),
                    occurred_at: at,
                    label: a.class.as_str().to_owned(),
                    confidence: a.confidence,
                    acknowledged_at: None,
                },
            },
            EventPayload::FaceMatchEvent(m) => Self::FaceMatch {
                event: FaceMatch::from_event(id, at, m),
            },
            EventPayload::CameraStateChanged(c) => Self::CameraState {
                event: CameraStateChange {
                    camera_id: c.camera_id.as_uuid(),
                    state: c.state.into(),
                    detail: c.detail,
                    at,
                },
            },
            EventPayload::SegmentWritten(s) => Self::SegmentWritten {
                event: SegmentWritten {
                    camera_id: s.camera_id.as_uuid(),
                    recording_id: s.recording_id.as_uuid(),
                    segment_id: s.segment_id.as_uuid(),
                    sequence: s.sequence,
                    duration_seconds: s.duration_seconds,
                    size_bytes: s.size_bytes,
                },
            },
            EventPayload::SystemHealth(h) => Self::SystemHealth {
                event: SystemHealth {
                    component: h.component,
                    status: h.status.into(),
                    detail: h.detail,
                    recorded_at: at,
                },
            },
            EventPayload::ReviewItem(r) => Self::ReviewItem { event: r.into() },
            EventPayload::AlertNotification(n) => Self::Alert { event: n.into() },
            EventPayload::FootageEvicted(e) => Self::FootageEvicted {
                event: FootageEvicted {
                    camera_id: e.camera_id.as_uuid(),
                    limit: e.limit.into(),
                    chunks: e.chunks,
                    event_chunks: e.event_chunks,
                    bytes: e.bytes,
                    started_at: e.started_at,
                    ended_at: e.ended_at,
                    at,
                },
            },
            EventPayload::FaceSeen(seen) => Self::FaceSeen { event: seen.into() },
            EventPayload::Lagged { .. } => return None,
        })
    }
}

/// The envelope's id and time are the persisted row's (the producer
/// publishes with `Event::with_identity`), so `id` acknowledges the row.
fn detection(id: EventId, at: Timestamp, d: falcon_core::DetectionEvent) -> DetectionEvent {
    DetectionEvent {
        id: id.as_uuid(),
        camera_id: d.camera_id.as_uuid(),
        recording_id: d.recording_id.map(|r| r.as_uuid()),
        segment_id: d.segment_id.map(|s| s.as_uuid()),
        occurred_at: at,
        label: d.label,
        confidence: d.confidence,
        bbox: d.bbox,
        acknowledged_at: None,
        review_item_id: d.review_item_id.map(|r| r.as_uuid()),
        plate: None,
    }
}
