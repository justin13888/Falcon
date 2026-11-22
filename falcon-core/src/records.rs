//! Analysis records: the detections, sound events and face matches the
//! vision subsystem produces, and the face gallery it matches against.
//!
//! They live here rather than in `falcon-db` because they cross a subsystem
//! boundary: `falcon-vision` writes them through the [`crate::DetectionSink`]
//! port and reads the gallery through [`crate::FaceGallery`], and
//! `falcon-db` persists them (adr/0029-crate-topology.pkl). Each mirrors one
//! table row in shape and uses the typed IDs so a caller cannot, e.g., pass a
//! `RecordingId` where a `SegmentId` is expected.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};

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
