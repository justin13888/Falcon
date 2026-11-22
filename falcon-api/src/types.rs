//! GraphQL surface types.
//!
//! All identifiers are exposed as the `ID` scalar (opaque string). The
//! [`crate::scalars`] module provides `IntoId` to convert from typed IDs and
//! `parse_*_id` helpers to go the other way.

use async_graphql::{ComplexObject, Context, Enum, FieldResult, ID, InputObject, SimpleObject};
use falcon_core::{
    AudioEvent, CameraId, CameraStateChangedEvent, DetectionEvent, EventId, FaceMatchEvent,
    SegmentWrittenEvent, SystemHealthEvent,
};
use falcon_db::{
    AudioEventRow, AuditLogEntry, Camera as DbCamera, DetectionEventRow,
    FaceIdentity as DbFaceIdentity, Recording as DbRecording, RecordingStatus,
    Segment as DbSegment, SystemEventRow, SystemEventSeverity,
};
use jiff::Timestamp;

use crate::scalars::{DateTime, IntoId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum CameraState {
    Disabled,
    Connecting,
    Healthy,
    Degraded,
    Unhealthy,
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
#[graphql(complex)]
pub(crate) struct Camera {
    pub id: ID,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    pub created_at: DateTime,
    pub updated_at: DateTime,
    /// The typed id behind `id`, for the complex resolvers below — never a
    /// schema field.
    #[graphql(skip)]
    pub typed_id: CameraId,
}

#[ComplexObject]
impl Camera {
    /// Whether this camera has an ONVIF endpoint configured for PTZ
    /// (api/graphql.md PTZ). A config-derived capability signal, not a live
    /// device probe — a device that answers but reports no PTZ service still
    /// refuses the mutations with `NOT_FOUND`.
    async fn ptz_supported(&self, ctx: &Context<'_>) -> FieldResult<bool> {
        let gctx = ctx.data_unchecked::<crate::context::GraphQLContext>();
        Ok(gctx.ptz.supports(self.typed_id).await)
    }

    /// The camera's **effective** motion zones (api/graphql.md zone
    /// surface): the `zones_json` override when one is set, else the config
    /// file's zones, else empty (the implicit whole-frame zone —
    /// stream/recording.md).
    async fn zones(&self, ctx: &Context<'_>) -> FieldResult<Vec<CameraZone>> {
        Ok(self.effective_zones(ctx).await?.0)
    }

    /// Where the effective zones come from: `MUTATION` when a `zones_json`
    /// override is set, `CONFIG` otherwise (config-file zones or none) —
    /// the honesty signal the zone editor needs before overwriting
    /// config-managed zones.
    async fn zones_source(&self, ctx: &Context<'_>) -> FieldResult<ZoneSource> {
        Ok(self.effective_zones(ctx).await?.1)
    }
}

impl Camera {
    async fn effective_zones(
        &self,
        ctx: &Context<'_>,
    ) -> FieldResult<(Vec<CameraZone>, ZoneSource)> {
        let gctx = ctx.data_unchecked::<crate::context::GraphQLContext>();
        match gctx
            .repositories
            .cameras
            .get_zones(self.typed_id)
            .await
            .map_err(crate::error::graphql_db_error)?
        {
            Some(zones) => Ok((
                zones.iter().map(CameraZone::from).collect(),
                ZoneSource::Mutation,
            )),
            None => Ok((
                gctx.config_zones
                    .get(&self.typed_id)
                    .map(|zones| zones.iter().map(CameraZone::from).collect())
                    .unwrap_or_default(),
                ZoneSource::Config,
            )),
        }
    }
}

/// One effective motion zone on a camera (api/graphql.md zone surface):
/// normalized `[0, 1]` polygon coordinates, origin top-left
/// (stream/recording.md "Per-camera polygon zones"); `sensitivity` is the
/// per-zone override, `null` = inherits the camera's `motion_sensitivity`.
#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct CameraZone {
    pub name: String,
    pub polygon: Vec<Vec<f64>>,
    pub sensitivity: Option<f64>,
}

impl From<&falcon_core::ZoneConfig> for CameraZone {
    fn from(z: &falcon_core::ZoneConfig) -> Self {
        Self {
            name: z.name.clone(),
            polygon: z.polygon.iter().map(|v| v.to_vec()).collect(),
            sensitivity: z.sensitivity.map(f64::from),
        }
    }
}

/// Where a camera's effective zones come from (api/graphql.md zone
/// surface).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum ZoneSource {
    /// Config-managed: the config file's `cameras.<label>.zones` (possibly
    /// none). The boot default, and the state `clearCameraZones` returns
    /// to.
    Config,
    /// A `setCameraZones` override persisted in `cameras.zones_json`,
    /// authoritative over the config file until cleared.
    Mutation,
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
            created_at: c.created_at.into(),
            updated_at: c.updated_at.into(),
            typed_id: c.id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum Status {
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
pub(crate) struct Recording {
    pub id: ID,
    pub camera_id: ID,
    pub started_at: DateTime,
    pub ended_at: Option<DateTime>,
    pub status: Status,
}

impl From<DbRecording> for Recording {
    fn from(r: DbRecording) -> Self {
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            started_at: r.started_at.into(),
            ended_at: r.ended_at.map(DateTime::from),
            status: r.status.into(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct Segment {
    pub id: ID,
    pub recording_id: ID,
    pub camera_id: ID,
    pub sequence: u64,
    pub started_at: DateTime,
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
            started_at: s.started_at.into(),
            duration_seconds: s.duration_seconds,
            size_bytes: s.size_bytes,
            content_type: s.content_type,
            storage_key: s.storage_key,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct DetectionEventOut {
    pub id: ID,
    pub camera_id: ID,
    pub recording_id: Option<ID>,
    pub segment_id: Option<ID>,
    pub occurred_at: DateTime,
    pub label: String,
    pub confidence: f32,
    pub bbox: Vec<f32>,
    pub acknowledged_at: Option<DateTime>,
}

impl From<DetectionEventRow> for DetectionEventOut {
    fn from(r: DetectionEventRow) -> Self {
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            recording_id: r.recording_id.map(IntoId::into_id),
            segment_id: r.segment_id.map(IntoId::into_id),
            occurred_at: r.occurred_at.into(),
            label: r.label,
            confidence: r.confidence,
            bbox: r.bbox.to_vec(),
            acknowledged_at: r.acknowledged_at.map(DateTime::from),
        }
    }
}

impl DetectionEventOut {
    /// Build from a bus envelope. The `id` and `occurred_at` come from the
    /// envelope — which the CV scheduler publishes with the persisted row's
    /// identity — so `id` is the same value a client passes to
    /// `acknowledgeDetection`. See api/graphql.md.
    #[must_use]
    pub(crate) fn from_event(id: EventId, occurred_at: Timestamp, e: DetectionEvent) -> Self {
        Self {
            id: id.into_id(),
            camera_id: e.camera_id.into_id(),
            recording_id: e.recording_id.map(IntoId::into_id),
            segment_id: e.segment_id.map(IntoId::into_id),
            occurred_at: occurred_at.into(),
            label: e.label,
            confidence: e.confidence,
            bbox: e.bbox.to_vec(),
            acknowledged_at: None,
        }
    }
}

/// One classified sound event (api/graphql.md `AudioEventOut`): the
/// `audio_events` row's columns 1:1. `label` is the pinned snake_case
/// `AudioClass` name (cv/audio.md "Class taxonomy").
#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct AudioEventOut {
    pub id: ID,
    pub camera_id: ID,
    pub recording_id: Option<ID>,
    pub segment_id: Option<ID>,
    pub occurred_at: DateTime,
    pub label: String,
    pub confidence: f32,
    pub acknowledged_at: Option<DateTime>,
}

impl From<AudioEventRow> for AudioEventOut {
    fn from(r: AudioEventRow) -> Self {
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            recording_id: r.recording_id.map(IntoId::into_id),
            segment_id: r.segment_id.map(IntoId::into_id),
            occurred_at: r.occurred_at.into(),
            label: r.label,
            confidence: r.confidence,
            acknowledged_at: r.acknowledged_at.map(DateTime::from),
        }
    }
}

impl AudioEventOut {
    /// Build from a bus envelope. `id`/`occurred_at` come from the envelope
    /// — which the audio analyzer publishes with the persisted row's
    /// identity — so `id` is the same value a client passes to
    /// `acknowledgeAudioEvent` (api/graphql.md "Event identity"). The
    /// envelope-built form has `acknowledgedAt = null`.
    #[must_use]
    pub(crate) fn from_event(id: EventId, occurred_at: Timestamp, e: AudioEvent) -> Self {
        Self {
            id: id.into_id(),
            camera_id: e.camera_id.into_id(),
            recording_id: e.recording_id.map(IntoId::into_id),
            segment_id: e.segment_id.map(IntoId::into_id),
            occurred_at: occurred_at.into(),
            label: e.class.as_str().to_string(),
            confidence: e.confidence,
            acknowledged_at: None,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct FaceIdentity {
    pub id: ID,
    pub name: String,
    pub description: Option<String>,
    pub created_at: DateTime,
    pub updated_at: DateTime,
}

impl From<DbFaceIdentity> for FaceIdentity {
    fn from(f: DbFaceIdentity) -> Self {
        Self {
            id: f.id.into_id(),
            name: f.name,
            description: f.description,
            created_at: f.created_at.into(),
            updated_at: f.updated_at.into(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct FaceMatch {
    pub id: ID,
    pub camera_id: ID,
    /// Footage this match came from. Null when the camera was not
    /// recording; a hint to resolve, never a guarantee the segment still
    /// exists (retention outlives nothing).
    pub recording_id: Option<ID>,
    pub segment_id: Option<ID>,
    pub identity_id: ID,
    pub enrollment_id: ID,
    pub identity_name: String,
    pub similarity: f32,
    pub occurred_at: DateTime,
    pub bbox: Vec<f32>,
}

impl From<falcon_db::FaceMatchWithIdentity> for FaceMatch {
    /// Build from a persisted row joined to its identity — the history
    /// query's path, as opposed to `from_event`'s live-subscription one.
    fn from(m: falcon_db::FaceMatchWithIdentity) -> Self {
        let r = m.r#match;
        Self {
            id: r.id.into_id(),
            camera_id: r.camera_id.into_id(),
            recording_id: r.recording_id.map(IntoId::into_id),
            segment_id: r.segment_id.map(IntoId::into_id),
            identity_id: r.identity_id.into_id(),
            enrollment_id: r.enrollment_id.into_id(),
            identity_name: m.identity_name,
            similarity: r.similarity,
            occurred_at: r.occurred_at.into(),
            bbox: r.bbox.to_vec(),
        }
    }
}

impl FaceMatch {
    /// Build from a bus envelope. `id`/`occurred_at` come from the envelope,
    /// which the CV scheduler publishes with the persisted row's identity.
    /// See api/graphql.md.
    #[must_use]
    pub(crate) fn from_event(id: EventId, occurred_at: Timestamp, m: FaceMatchEvent) -> Self {
        Self {
            id: id.into_id(),
            camera_id: m.camera_id.into_id(),
            recording_id: m.recording_id.map(IntoId::into_id),
            segment_id: m.segment_id.map(IntoId::into_id),
            identity_id: m.identity_id.into_id(),
            enrollment_id: m.enrollment_id.into_id(),
            identity_name: m.identity_name,
            similarity: m.similarity,
            occurred_at: occurred_at.into(),
            bbox: m.bbox.to_vec(),
        }
    }
}

/// One device that answered a WS-Discovery probe, enriched with whatever
/// the configured ONVIF credentials allowed.
///
/// `streamUrl` is what makes this useful: it is the RTSP URI the device
/// itself reports for its first media profile, so `addCamera` can be
/// pre-filled with a URL that came from the camera rather than one an
/// operator guessed.
#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct DiscoveredCamera {
    /// The device's stable endpoint reference, when it sent one.
    pub endpoint_reference: Option<String>,
    /// The socket address the reply came from.
    pub address: String,
    /// The ONVIF device-service URL — `onvif_url` in a camera config.
    pub device_url: Option<String>,
    /// Manufacturer and model, when credentials allowed `GetDeviceInformation`.
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    /// The RTSP URI of the device's first profile, credentials permitting.
    /// Any `user:pass@` the device inlined is stripped.
    pub stream_url: Option<String>,
    /// Why enrichment stopped, when it did. Surfaced rather than swallowed:
    /// "authentication failed" and "unreachable" need different responses.
    pub error: Option<String>,
}

impl From<crate::discovery::DiscoveredDeviceInfo> for DiscoveredCamera {
    fn from(d: crate::discovery::DiscoveredDeviceInfo) -> Self {
        Self {
            endpoint_reference: d.endpoint_reference,
            address: d.address,
            device_url: d.device_url,
            manufacturer: None,
            model: None,
            stream_url: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum HealthStatus {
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
pub(crate) struct SystemHealth {
    pub component: String,
    pub status: HealthStatus,
    pub detail: Option<String>,
    pub recorded_at: DateTime,
}

impl SystemHealth {
    /// Build from a bus envelope. `recorded_at` is the envelope's `at`, not a
    /// fresh `Timestamp::now()` at mapping time. System-health events have no
    /// persisted row, so the envelope carries `Event::new`'s creation time.
    pub(crate) fn from_event(recorded_at: Timestamp, e: SystemHealthEvent) -> Self {
        Self {
            component: e.component,
            status: e.status.into(),
            detail: e.detail,
            recorded_at: recorded_at.into(),
        }
    }

    pub(crate) fn from_row(r: SystemEventRow) -> Self {
        Self {
            component: r.component,
            status: match r.severity {
                SystemEventSeverity::Info => HealthStatus::Up,
                SystemEventSeverity::Warn => HealthStatus::Degraded,
                SystemEventSeverity::Error => HealthStatus::Down,
            },
            detail: Some(r.message),
            recorded_at: r.occurred_at.into(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct LiveStream {
    pub camera_id: ID,
    pub master_url: String,
    pub playlist_url: String,
}

/// Result of the `playbackTimeline` query (api/graphql.md "Historical
/// playback"): the one composite a playback UI needs to draw a scrub bar —
/// recording boundaries, per-segment timing, and the holes.
#[derive(Debug, Clone, SimpleObject)]
pub struct PlaybackTimeline {
    pub camera_id: ID,
    /// The requested window bounds, echoed verbatim.
    pub from: DateTime,
    pub to: DateTime,
    pub recordings: Vec<PlaybackRecording>,
    pub gaps: Vec<PlaybackGap>,
    /// Segment rows in this page.
    pub segment_count: u64,
    /// A full page was returned — the client pages by advancing `offset`.
    pub has_more: bool,
    /// Absolute URL of the time-range VOD playlist for the *requested*
    /// window (not the returned page). Route grammar owned by stream/hls.md.
    pub vod_playlist_url: String,
}

/// One recording's slice of the timeline window, its segments in `sequence`
/// order. Boundaries between recordings become `#EXT-X-DISCONTINUITY` in the
/// VOD playlist, which is why they are exposed explicitly.
#[derive(Debug, Clone, SimpleObject)]
pub struct PlaybackRecording {
    pub recording_id: ID,
    pub started_at: DateTime,
    pub ended_at: Option<DateTime>,
    pub status: Status,
    pub segments: Vec<PlaybackSegment>,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct PlaybackSegment {
    pub segment_id: ID,
    pub sequence: u64,
    pub started_at: DateTime,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub is_keyframe_aligned: bool,
}

impl From<&DbSegment> for PlaybackSegment {
    fn from(s: &DbSegment) -> Self {
        Self {
            segment_id: s.id.into_id(),
            sequence: s.sequence,
            started_at: s.started_at.into(),
            duration_seconds: s.duration_seconds,
            size_bytes: s.size_bytes,
            is_keyframe_aligned: s.is_keyframe_aligned,
        }
    }
}

/// A hole in the timeline. Deliberately untyped by cause (api/graphql.md
/// D6): retention deletion, a camera outage, and a never-recorded window are
/// indistinguishable in the metadata plane.
#[derive(Debug, Clone, SimpleObject)]
pub struct PlaybackGap {
    pub from: DateTime,
    pub to: DateTime,
    pub duration_seconds: f64,
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct CameraStateChange {
    pub camera_id: ID,
    pub state: CameraState,
    pub detail: Option<String>,
    pub at: DateTime,
}

impl CameraStateChange {
    /// Build from a bus envelope. `at` is the envelope's `at`, not a fresh
    /// `Timestamp::now()` at mapping time. Camera-state changes have no persisted
    /// row, so the envelope carries `Event::new`'s creation time.
    #[must_use]
    pub(crate) fn from_event(at: Timestamp, e: CameraStateChangedEvent) -> Self {
        Self {
            camera_id: e.camera_id.into_id(),
            state: e.state.into(),
            detail: e.detail,
            at: at.into(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct SegmentWritten {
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
pub(crate) struct MeOut {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, SimpleObject)]
pub(crate) struct AuditEntry {
    pub id: ID,
    pub occurred_at: DateTime,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
}

impl From<AuditLogEntry> for AuditEntry {
    fn from(a: AuditLogEntry) -> Self {
        Self {
            id: a.id.into_id(),
            occurred_at: a.occurred_at.into(),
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
pub(crate) struct AddCameraInput {
    pub name: String,
    pub url: String,
    pub transport: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
pub(crate) struct UpdateCameraInput {
    pub id: ID,
    pub name: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
pub(crate) struct DetectionFilterInput {
    pub camera_id: Option<ID>,
    pub label: Option<String>,
    pub since: Option<DateTime>,
    pub until: Option<DateTime>,
    pub only_unacknowledged: Option<bool>,
}

/// Field-for-field the same shape as [`DetectionFilterInput`], mapped onto
/// `falcon_db::AudioFilter` in the resolver (api/graphql.md).
#[derive(Debug, Clone, Default, InputObject)]
pub(crate) struct AudioFilterInput {
    pub camera_id: Option<ID>,
    pub label: Option<String>,
    pub since: Option<DateTime>,
    pub until: Option<DateTime>,
    pub only_unacknowledged: Option<bool>,
}

#[derive(Debug, Clone, InputObject)]
pub(crate) struct EnrollFaceInput {
    pub identity_id: Option<ID>,
    pub name: String,
    pub embedding: Vec<f32>,
}

/// One zone in a `setCameraZones` write (api/graphql.md zone surface):
/// field-for-field the shape of a config `[[cameras.X.zones]]` entry, so
/// the editor writes the same values a human hand-edits in the TOML
/// (stream/recording.md).
#[derive(Debug, Clone, InputObject)]
pub(crate) struct ZoneInput {
    pub name: String,
    /// `[x, y]` pairs, at least 3, every coordinate in `[0.0, 1.0]`.
    pub polygon: Vec<Vec<f64>>,
    /// Per-zone firing fraction in `(0.0, 1.0]`; absent inherits the
    /// camera's `motion_sensitivity`.
    pub sensitivity: Option<f64>,
}

#[derive(Debug, Clone, InputObject)]
pub(crate) struct SetCameraZonesInput {
    pub camera_id: ID,
    /// The complete new zone list — the write replaces, it does not merge.
    /// An empty list is a legal override: "no zones" (the implicit
    /// whole-frame zone), distinct from `clearCameraZones` (back to
    /// config-managed).
    pub zones: Vec<ZoneInput>,
}

// ---------------------------------------------------------------------------
// PTZ (api/graphql.md "PTZ", D9)
// ---------------------------------------------------------------------------

/// One device-side PTZ preset (api/graphql.md `PtzPreset`): `token` is the
/// device's opaque handle, passed back verbatim to `ptzGotoPreset` — Falcon
/// stores no preset state of its own (D9).
#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "PtzPreset")]
pub(crate) struct PtzPresetOut {
    pub token: String,
    pub name: Option<String>,
}

impl From<falcon_ingest::PtzPreset> for PtzPresetOut {
    fn from(p: falcon_ingest::PtzPreset) -> Self {
        Self {
            token: p.token,
            name: p.name,
        }
    }
}

/// `ptzContinuousMove` input: normalized velocities in `[-1.0, 1.0]`;
/// `timeout_seconds` is the device-enforced deadman (absent = the device
/// default).
#[derive(Debug, Clone, InputObject)]
pub(crate) struct PtzContinuousMoveInput {
    pub camera_id: ID,
    pub pan: Option<f64>,
    pub tilt: Option<f64>,
    pub zoom: Option<f64>,
    pub timeout_seconds: Option<f64>,
}

/// `ptzStop` input: both axes default to `true` (stop everything).
#[derive(Debug, Clone, InputObject)]
pub(crate) struct PtzStopInput {
    pub camera_id: ID,
    pub pan_tilt: Option<bool>,
    pub zoom: Option<bool>,
}

/// `ptzAbsoluteMove` input: pan/tilt in `[-1.0, 1.0]`, zoom position in
/// `[0.0, 1.0]`, speed in `(0.0, 1.0]` (absent = the device default).
#[derive(Debug, Clone, InputObject)]
pub(crate) struct PtzAbsoluteMoveInput {
    pub camera_id: ID,
    pub pan: Option<f64>,
    pub tilt: Option<f64>,
    pub zoom: Option<f64>,
    pub speed: Option<f64>,
}

/// `ptzRelativeMove` input: normalized translations in `[-1.0, 1.0]`, speed
/// in `(0.0, 1.0]` (absent = the device default).
#[derive(Debug, Clone, InputObject)]
pub(crate) struct PtzRelativeMoveInput {
    pub camera_id: ID,
    pub pan: Option<f64>,
    pub tilt: Option<f64>,
    pub zoom: Option<f64>,
    pub speed: Option<f64>,
}
