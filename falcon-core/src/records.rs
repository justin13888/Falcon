//! Analysis records: the detections, sound events and face matches the
//! vision subsystem produces, and the face gallery it matches against.
//!
//! They live here rather than in `falcon-db` because they cross a subsystem
//! boundary: `falcon-vision` writes them through the [`crate::DetectionSink`]
//! port and reads the gallery through [`crate::FaceGallery`], and
//! `falcon-db` persists them (adr/0029-crate-topology.pkl). Each mirrors one
//! table row in shape and uses the typed IDs so a caller cannot, e.g., pass a
//! `RecordingId` where a `SegmentId` is expected.
//!
//! Review items (adr/0038) cross the same boundary through
//! [`crate::ReviewSink`].

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, ReviewItemId, SegmentId,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<Timestamp>,
    /// The review item this detection was reported under (adr/0038), or
    /// `None` for detections from a pipeline that groups none.
    pub review_item_id: Option<ReviewItemId>,
}

/// How much attention a review item asks for (adr/0038).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeverity {
    /// At least one of its objects counted in a zone, or the camera has no
    /// zones.
    Alert,
    /// Objects were tracked, but none counted in a zone.
    Detection,
}

impl ReviewSeverity {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Detection => "detection",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "alert" => Some(Self::Alert),
            "detection" => Some(Self::Detection),
            _ => None,
        }
    }
}

/// One review item: the tracked objects of one camera grouped into one
/// event (adr/0038). Analysis writes everything up to `zones`; the three
/// marks are a reviewer's, written only through the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewItemRow {
    pub id: ReviewItemId,
    pub camera_id: CameraId,
    pub severity: ReviewSeverity,
    /// When its first object was confirmed.
    pub started_at: Timestamp,
    /// When its last object was last seen; `None` while it is open.
    pub ended_at: Option<Timestamp>,
    /// Every label tracked in it, sorted and unique.
    pub labels: Vec<String>,
    /// Every zone an object of it counted in, sorted and unique.
    pub zones: Vec<String>,
    /// The footage being recorded when it opened, as a hint like a
    /// detection's.
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub acknowledged_at: Option<Timestamp>,
    pub bookmarked_at: Option<Timestamp>,
    pub false_positive_at: Option<Timestamp>,
}

/// One classified sound event (db/schema.md migration 0005). Mirrors the
/// `audio_events` table 1:1 — `detection_events`' structural twin without
/// the bbox columns. `label` holds an [`crate::AudioClass`] snake_case
/// name; validity is enforced by the writer, not `CHECK` (D5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    pub acknowledged_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceIdentity {
    pub id: FaceIdentityId,
    pub name: String,
    pub description: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceEnrollment {
    pub id: FaceEnrollmentId,
    pub identity_id: FaceIdentityId,
    /// Length 512 (f32 little-endian on disk, owned `Vec<f32>` in memory).
    pub embedding: Vec<f32>,
    pub source_storage_key: Option<String>,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceMatchRow {
    pub id: EventId,
    pub camera_id: CameraId,
    /// The recording and segment being written when this face was matched,
    /// or `None` when the camera was not recording (or the analyzer had no
    /// cursor). A hint to resolve, not a guarantee the row still exists —
    /// retention deletes segments while their events remain.
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub identity_id: FaceIdentityId,
    pub enrollment_id: FaceEnrollmentId,
    pub occurred_at: Timestamp,
    pub similarity: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<Timestamp>,
}
