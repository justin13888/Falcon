//! Domain types stored in the database.
//!
//! Each struct mirrors a single table row in shape but uses the typed IDs
//! from [`falcon_core`] so callers can't, e.g., pass a `RecordingId` where
//! a `SegmentId` is expected.

use falcon_core::{
    ApiTokenId, CameraId, CameraState, EventId, RecordingId, SegmentId, SessionId, UserId,
};
// The analysis records cross the vision/db boundary, so they are defined in
// `falcon-core` (adr/0029-crate-topology.pkl) and re-exported here for the
// repositories that persist them.
pub use falcon_core::{
    AudioEventRow, DetectionEventRow, FaceEnrollment, FaceIdentity, FaceMatchRow,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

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
/// the chunk `storage_key` names (migration 0010, adr/0008).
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
/// fragments of one recording (migration 0010, adr/0008).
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
    /// sealed (migration 0014, adr/0043).
    pub motion: bool,
    /// What retention decided to keep it as.
    pub tier: ChunkTier,
}

/// What retention keeps a sealed chunk as (adr/0043).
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: EventId,
    pub occurred_at: Timestamp,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
    pub details: Option<serde_json::Value>,
}

/// What an account may do (adr/0005): each role holds every permission of
/// the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Watches live and recorded footage and reads events.
    Viewer,
    /// A viewer who also acknowledges, bookmarks and marks events.
    Operator,
    /// Configures cameras, faces, accounts and tokens, and reads the audit
    /// log; sees every camera.
    Admin,
}

impl Role {
    /// The pinned `users.role` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    /// Parse a `users.role` value; `None` outside the pinned set.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "viewer" => Self::Viewer,
            "operator" => Self::Operator,
            "admin" => Self::Admin,
            _ => return None,
        })
    }
}

/// An account (`users` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: UserId,
    /// Lowercased; unique.
    pub username: String,
    pub display_name: Option<String>,
    /// argon2id PHC string; `None` for an account that only signs in
    /// through OIDC.
    pub password_hash: Option<String>,
    pub role: Role,
    /// Sees every camera, present and future, without per-camera grants.
    /// An admin sees every camera whatever this says.
    pub all_cameras: bool,
    /// A disabled account authenticates nothing: its sessions and tokens
    /// stay stored but are refused.
    pub disabled: bool,
    /// The OIDC issuer and `sub` this account is linked to, if any.
    pub oidc: Option<OidcLink>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// The OIDC identity an account is linked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcLink {
    pub issuer: String,
    pub subject: String,
}

/// How a session's secret travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTransport {
    /// An HttpOnly cookie, for the web client.
    Cookie,
    /// An `Authorization: Bearer` token, for apps and the CLI.
    Bearer,
}

impl SessionTransport {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cookie => "cookie",
            Self::Bearer => "bearer",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "cookie" => Self::Cookie,
            "bearer" => Self::Bearer,
            _ => return None,
        })
    }
}

/// A server-side login session (`sessions` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    /// Hex SHA-256 of the secret the client holds.
    pub token_hash: String,
    pub user_id: UserId,
    pub transport: SessionTransport,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

/// A scoped API token (`api_tokens` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiToken {
    pub id: ApiTokenId,
    /// Hex SHA-256 of the secret the client holds.
    pub token_hash: String,
    pub user_id: UserId,
    pub name: String,
    /// Scope names, as the API defines them.
    pub scopes: Vec<String>,
    pub created_at: Timestamp,
    /// `None` never expires.
    pub expires_at: Option<Timestamp>,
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
    fn role_and_transport_round_trip_and_order() {
        for r in [Role::Viewer, Role::Operator, Role::Admin] {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert!(Role::Viewer < Role::Operator && Role::Operator < Role::Admin);
        assert_eq!(Role::parse("root"), None);
        for t in [SessionTransport::Cookie, SessionTransport::Bearer] {
            assert_eq!(SessionTransport::parse(t.as_str()), Some(t));
        }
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
