//! GraphQL surface types.
//!
//! All identifiers are exposed as the `ID` scalar (opaque string). The
//! [`crate::scalars`] module provides `IntoId` to convert from typed IDs and
//! `parse_*_id` helpers to go the other way.

use async_graphql::{Enum, ID, InputObject, SimpleObject};
use chrono::{DateTime, Utc};
use falcon_core::{
    CameraStateChangedEvent, DetectionEvent, FaceMatchEvent, SegmentWrittenEvent,
    SystemHealthEvent,
};
use falcon_db::{
    AuditLogEntry, Camera as DbCamera, CameraDbState, DetectionEventRow,
    FaceIdentity as DbFaceIdentity, FaceMatchRow, Recording as DbRecording, RecordingStatus,
    Segment as DbSegment, SystemEventRow, SystemEventSeverity,
};

use crate::scalars::IntoId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum CameraState {
    Disabled,
    Connecting,
    Healthy,
    Degraded,
    Unhealthy,
}

impl From<CameraDbState> for CameraState {
    fn from(s: CameraDbState) -> Self {
        match s {
            CameraDbState::Disabled => Self::Disabled,
            CameraDbState::Connecting => Self::Connecting,
            CameraDbState::Healthy => Self::Healthy,
            CameraDbState::Degraded => Self::Degraded,
            CameraDbState::Unhealthy => Self::Unhealthy,
        }
    }
}

impl From<falcon_core::CameraState> for CameraState {
    fn from(s: falcon_core::CameraState) -> Self {
        match s {
            falcon_core::CameraState::Connecting => Self::Connecting,
            falcon_core::CameraState::Healthy => Self::Healthy,
            falcon_core::CameraState::Degraded => Self::Degraded,
            falcon_core::CameraState::Unhealthy => Self::Unhealthy,
            falcon_core::CameraState::Disabled => Self::Disabled,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct Camera {
    pub id: ID,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<DbCamera> for Camera {
    fn from(c: DbCamera) -> Self {
        Self {
            id: c.id.into_id(),
            name: c.name,
            url: c.url,
            transport: c.transport,
            state: c.state.into(),
            state_detail: c.state_detail,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum Status {
    Active,
    Completed,
    Failed,
}

impl From<RecordingStatus> for Status {
    fn from(s: RecordingStatus) -> Self {
        match s {
            RecordingStatus::Active => Self::Active,
            RecordingStatus::Completed => Self::Completed,
            RecordingStatus::Failed => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct Recording {
    pub id: ID,
    pub camera_id: ID,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status: Status,
}

impl From<DbRecording> for Recording {
    fn from(r: DbRecording) -> Self {
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            started_at: r.started_at,
            ended_at: r.ended_at,
            status: r.status.into(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct Segment {
    pub id: ID,
    pub recording_id: ID,
    pub camera_id: ID,
    pub sequence: u64,
    pub started_at: DateTime<Utc>,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub content_type: String,
    pub storage_key: String,
}

impl From<DbSegment> for Segment {
    fn from(s: DbSegment) -> Self {
        Self {
            id: s.id.into_id(),
            recording_id: s.recording_id.into_id(),
            camera_id: s.camera_id.into_id(),
            sequence: s.sequence,
            started_at: s.started_at,
            duration_seconds: s.duration_seconds,
            size_bytes: s.size_bytes,
            content_type: s.content_type,
            storage_key: s.storage_key,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct DetectionEventOut {
    pub id: ID,
    pub camera_id: ID,
    pub recording_id: Option<ID>,
    pub segment_id: Option<ID>,
    pub occurred_at: DateTime<Utc>,
    pub label: String,
    pub confidence: f32,
    pub bbox: Vec<f32>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

impl From<DetectionEventRow> for DetectionEventOut {
    fn from(r: DetectionEventRow) -> Self {
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            recording_id: r.recording_id.map(IntoId::into_id),
            segment_id: r.segment_id.map(IntoId::into_id),
            occurred_at: r.occurred_at,
            label: r.label,
            confidence: r.confidence,
            bbox: r.bbox.to_vec(),
            acknowledged_at: r.acknowledged_at,
        }
    }
}

impl From<DetectionEvent> for DetectionEventOut {
    fn from(e: DetectionEvent) -> Self {
        Self {
            id: falcon_core::EventId::new().into_id(),
            camera_id: e.camera_id.into_id(),
            recording_id: e.recording_id.map(IntoId::into_id),
            segment_id: e.segment_id.map(IntoId::into_id),
            occurred_at: Utc::now(),
            label: e.label,
            confidence: e.confidence,
            bbox: e.bbox.to_vec(),
            acknowledged_at: None,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct FaceIdentity {
    pub id: ID,
    pub name: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<DbFaceIdentity> for FaceIdentity {
    fn from(f: DbFaceIdentity) -> Self {
        Self {
            id: f.id.into_id(),
            name: f.name,
            description: f.description,
            created_at: f.created_at,
            updated_at: f.updated_at,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct FaceMatch {
    pub id: ID,
    pub camera_id: ID,
    pub identity_id: ID,
    pub enrollment_id: ID,
    pub identity_name: String,
    pub similarity: f32,
    pub occurred_at: DateTime<Utc>,
    pub bbox: Vec<f32>,
}

impl From<FaceMatchEvent> for FaceMatch {
    fn from(m: FaceMatchEvent) -> Self {
        Self {
            id: falcon_core::EventId::new().into_id(),
            camera_id: m.camera_id.into_id(),
            identity_id: m.identity_id.into_id(),
            enrollment_id: m.enrollment_id.into_id(),
            identity_name: m.identity_name,
            similarity: m.similarity,
            occurred_at: Utc::now(),
            bbox: m.bbox.to_vec(),
        }
    }
}

impl FaceMatch {
    pub fn from_row_with_name(row: FaceMatchRow, name: String) -> Self {
        Self {
            id: row.id.into_id(),
            camera_id: row.camera_id.into_id(),
            identity_id: row.identity_id.into_id(),
            enrollment_id: row.enrollment_id.into_id(),
            identity_name: name,
            similarity: row.similarity,
            occurred_at: row.occurred_at,
            bbox: row.bbox.to_vec(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum HealthStatus {
    Up,
    Degraded,
    Down,
}

impl From<falcon_core::HealthStatus> for HealthStatus {
    fn from(s: falcon_core::HealthStatus) -> Self {
        match s {
            falcon_core::HealthStatus::Up => Self::Up,
            falcon_core::HealthStatus::Degraded => Self::Degraded,
            falcon_core::HealthStatus::Down => Self::Down,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct SystemHealth {
    pub component: String,
    pub status: HealthStatus,
    pub detail: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

impl SystemHealth {
    pub fn from_event(e: SystemHealthEvent) -> Self {
        Self {
            component: e.component,
            status: e.status.into(),
            detail: e.detail,
            recorded_at: Utc::now(),
        }
    }

    pub fn from_row(r: SystemEventRow) -> Self {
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

#[derive(Debug, Clone, SimpleObject)]
pub struct LiveStream {
    pub camera_id: ID,
    pub master_url: String,
    pub playlist_url: String,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct CameraStateChange {
    pub camera_id: ID,
    pub state: CameraState,
    pub detail: Option<String>,
    pub at: DateTime<Utc>,
}

impl From<CameraStateChangedEvent> for CameraStateChange {
    fn from(e: CameraStateChangedEvent) -> Self {
        Self {
            camera_id: e.camera_id.into_id(),
            state: e.state.into(),
            detail: e.detail,
            at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct SegmentWritten {
    pub camera_id: ID,
    pub recording_id: ID,
    pub segment_id: ID,
    pub sequence: u64,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub storage_key: String,
}

impl From<SegmentWrittenEvent> for SegmentWritten {
    fn from(e: SegmentWrittenEvent) -> Self {
        Self {
            camera_id: e.camera_id.into_id(),
            recording_id: e.recording_id.into_id(),
            segment_id: e.segment_id.into_id(),
            sequence: e.sequence,
            duration_seconds: e.duration_seconds,
            size_bytes: e.size_bytes,
            storage_key: e.storage_key,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub struct MeOut {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AuditEntry {
    pub id: ID,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
}

impl From<AuditLogEntry> for AuditEntry {
    fn from(a: AuditLogEntry) -> Self {
        Self {
            id: a.id.into_id(),
            occurred_at: a.occurred_at,
            actor: a.actor,
            action: a.action,
            resource: a.resource,
            resource_id: a.resource_id,
        }
    }
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, InputObject)]
pub struct AddCameraInput {
    pub name: String,
    pub url: String,
    pub transport: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
pub struct UpdateCameraInput {
    pub id: ID,
    pub name: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
pub struct DetectionFilterInput {
    pub camera_id: Option<ID>,
    pub label: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub only_unacknowledged: Option<bool>,
}

#[derive(Debug, Clone, InputObject)]
pub struct EnrollFaceInput {
    pub identity_id: Option<ID>,
    pub name: String,
    pub embedding: Vec<f32>,
}
