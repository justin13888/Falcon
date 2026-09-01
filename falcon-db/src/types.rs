//! Domain types stored in the database.
//!
//! Each struct mirrors a single table row in shape but uses the typed IDs
//! from [`falcon_core`] so callers can't, e.g., pass a `RecordingId` where
//! a `SegmentId` is expected.

use chrono::{DateTime, Utc};
use falcon_core::{
    CameraId, CameraState, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Camera {
    pub id: CameraId,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Map the canonical [`CameraState`] to its pinned `cameras.state` database
/// string (`disabled|connecting|healthy|degraded|unhealthy`). This is the
/// only place `falcon-db` encodes the enum; there is no parallel DB enum.
#[must_use]
pub fn camera_state_as_db_str(state: CameraState) -> &'static str {
    match state {
        CameraState::Disabled => "disabled",
        CameraState::Connecting => "connecting",
        CameraState::Healthy => "healthy",
        CameraState::Degraded => "degraded",
        CameraState::Unhealthy => "unhealthy",
    }
}

/// Parse a `cameras.state` database string into the canonical [`CameraState`].
/// Returns `None` for any value outside the pinned set.
#[must_use]
pub fn parse_camera_db_state(s: &str) -> Option<CameraState> {
    Some(match s {
        "disabled" => CameraState::Disabled,
        "connecting" => CameraState::Connecting,
        "healthy" => CameraState::Healthy,
        "degraded" => CameraState::Degraded,
        "unhealthy" => CameraState::Unhealthy,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    pub id: RecordingId,
    pub camera_id: CameraId,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status: RecordingStatus,
    /// Storage key of this recording's `init.m4s`, set by the recorder after
    /// the init upload (migration 0004). `None` for pre-0004 rows and
    /// recordings that died before uploading the init segment.
    pub init_storage_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStatus {
    Active,
    Completed,
    Failed,
}

impl RecordingStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => Self::Active,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub id: SegmentId,
    pub recording_id: RecordingId,
    pub camera_id: CameraId,
    pub sequence: u64,
    pub started_at: DateTime<Utc>,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub storage_key: String,
    pub content_type: String,
    pub is_keyframe_aligned: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: DateTime<Utc>,
    pub label: String,
    pub confidence: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<DateTime<Utc>>,
}

/// One classified sound event (db/schema.md migration 0005). Mirrors the
/// `audio_events` table 1:1 — `detection_events`' structural twin without
/// the bbox columns. `label` holds an [`falcon_core::AudioClass`] snake_case
/// name; validity is enforced by the writer, not `CHECK` (D5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: DateTime<Utc>,
    pub label: String,
    pub confidence: f32,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceIdentity {
    pub id: FaceIdentityId,
    pub name: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceEnrollment {
    pub id: FaceEnrollmentId,
    pub identity_id: FaceIdentityId,
    /// Length 512 (f32 little-endian on disk, owned `Vec<f32>` in memory).
    pub embedding: Vec<f32>,
    pub source_storage_key: Option<String>,
    pub created_at: DateTime<Utc>,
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
    pub occurred_at: DateTime<Utc>,
    pub similarity: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<DateTime<Utc>>,
}

/// A face match together with the identity it matched, as returned by the
/// history queries.
///
/// The name comes from a SQL join rather than a per-row lookup: a page of
/// matches would otherwise be a page of extra queries, and the join is
/// sound because `face_matches.identity_id` cascades on identity delete, so
/// a match cannot outlive the identity it names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceMatchWithIdentity {
    pub r#match: FaceMatchRow,
    pub identity_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemEventRow {
    pub id: EventId,
    pub occurred_at: DateTime<Utc>,
    pub component: String,
    pub severity: SystemEventSeverity,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemEventSeverity {
    Info,
    Warn,
    Error,
}

impl SystemEventSeverity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: EventId,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
    pub details: Option<serde_json::Value>,
}

/// Encode an f32 embedding as little-endian bytes for BLOB storage.
#[must_use]
pub fn encode_embedding(embedding: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(embedding.len() * 4);
    for v in embedding {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode an f32 embedding from little-endian BLOB bytes. Rejects inputs
/// that aren't a multiple of 4 bytes.
pub fn decode_embedding(bytes: &[u8]) -> Result<Vec<f32>, &'static str> {
    if !bytes.len().is_multiple_of(4) {
        return Err("embedding blob must be a multiple of 4 bytes");
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        // chunks_exact yields exact 4-byte slices, so try_into never fails.
        let arr: [u8; 4] = chunk
            .try_into()
            .map_err(|_| "chunks_exact produced wrong length")?;
        out.push(f32::from_le_bytes(arr));
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn embedding_round_trips() {
        let v: Vec<f32> = (0..512).map(|i| (i as f32) * 0.001).collect();
        let bytes = encode_embedding(&v);
        assert_eq!(bytes.len(), 2048);
        let back = decode_embedding(&bytes).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn embedding_rejects_odd_length() {
        assert!(decode_embedding(&[1, 2, 3]).is_err());
    }

    #[test]
    fn camera_state_round_trip() {
        for s in [
            CameraState::Disabled,
            CameraState::Connecting,
            CameraState::Healthy,
            CameraState::Degraded,
            CameraState::Unhealthy,
        ] {
            assert_eq!(parse_camera_db_state(camera_state_as_db_str(s)), Some(s));
        }
    }
}
