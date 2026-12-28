//! Domain types stored in the database.
//!
//! Each struct mirrors a single table row in shape but uses the typed IDs
//! from [`falcon_core`] so callers can't, e.g., pass a `RecordingId` where
//! a `SegmentId` is expected.

mod accounts;

use falcon_core::{CameraId, CameraState, EventId, RecordingId, SegmentId};
// The analysis records cross the vision/db boundary, so they are defined in
// `falcon-core` (adr/0077) and re-exported here for the
// repositories that persist them.
pub use falcon_core::{
    AudioEventRow, DetectionEventRow, FaceEnrollment, FaceIdentity, FaceMatchRow,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

pub use accounts::{ApiToken, AuditLogEntry, OidcLink, Role, Session, SessionTransport, User};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Camera {
    pub id: CameraId,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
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
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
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

/// One fragment of footage, about two seconds, and its entry in the
/// fragment index: the bytes are `size_bytes` long at `byte_offset` inside
/// the chunk `storage_key` names (migration 0010, adr/0036).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub id: SegmentId,
    pub recording_id: RecordingId,
    pub camera_id: CameraId,
    pub sequence: u64,
    pub started_at: Timestamp,
    pub duration_seconds: f64,
    /// Stored length in the chunk, which with encryption on includes the
    /// seal's nonce and tag.
    pub size_bytes: u64,
    /// The chunk holding this fragment, shared with its other fragments.
    pub storage_key: String,
    /// Where the fragment's bytes start in its chunk.
    pub byte_offset: u64,
    pub content_type: String,
    pub is_keyframe_aligned: bool,
}

/// A chunk: one stored object of about a minute holding consecutive
/// fragments of one recording (migration 0010, adr/0036).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    /// The object's key, and the chunk's identity.
    pub storage_key: String,
    pub recording_id: RecordingId,
    pub camera_id: CameraId,
    pub started_at: Timestamp,
    /// End of the last fragment once sealed; `started_at` while open.
    pub ended_at: Timestamp,
    /// The uploaded object's size once sealed; 0 while open.
    pub size_bytes: u64,
    pub state: ChunkState,
    /// Whether the camera's motion gate saw motion in it, set when it is
    /// sealed (migration 0015, adr/0066).
    pub motion: bool,
    /// What retention decided to keep it as.
    pub tier: ChunkTier,
}

/// What retention keeps a sealed chunk as (adr/0066).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkTier {
    /// Not decided yet: every chunk until retention judges it.
    Pending,
    /// Kept the camera's `continuous_days`.
    Continuous,
    /// Overlaps a review item: kept the longer of `continuous_days` and
    /// `event_days`.
    Event,
    /// Deleted at the next sweep.
    Discard,
}

/// Why footage was deleted (adr/0095).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionReason {
    /// The camera's recording mode does not keep it.
    Discarded,
    /// It was past the days its tier is kept.
    Expired,
    /// The camera was over its quota.
    Quota,
    /// The store was filling up.
    Evicted,
}

impl DeletionReason {
    const ALL: [Self; 4] = [Self::Discarded, Self::Expired, Self::Quota, Self::Evicted];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discarded => "discarded",
            Self::Expired => "expired",
            Self::Quota => "quota",
            Self::Evicted => "evicted",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == s)
    }
}

/// What was deleted of an hour of a camera's footage for one reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootageDeletion {
    pub camera_id: CameraId,
    pub reason: DeletionReason,
    /// Start of the earliest chunk deleted.
    pub started_at: Timestamp,
    /// End of the latest. What was kept in between is not told apart here.
    pub ended_at: Timestamp,
    pub chunks: u64,
    pub size_bytes: u64,
    /// When the last of them was deleted.
    pub deleted_at: Timestamp,
}

impl ChunkTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Continuous => "continuous",
            Self::Event => "event",
            Self::Discard => "discard",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "continuous" => Self::Continuous,
            "event" => Self::Event,
            "discard" => Self::Discard,
            _ => return None,
        })
    }
}

/// Whether a chunk is still being appended to in the spool, or uploaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkState {
    Open,
    Sealed,
}

impl ChunkState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Sealed => "sealed",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => Self::Open,
            "sealed" => Self::Sealed,
            _ => return None,
        })
    }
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
    pub occurred_at: Timestamp,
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
    let (chunks, []) = bytes.as_chunks::<4>() else {
        return Err("embedding blob must be a multiple of 4 bytes");
    };
    Ok(chunks.iter().copied().map(f32::from_le_bytes).collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
