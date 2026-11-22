//! GraphQL schema: Query / Mutation / Subscription roots.

use async_graphql::{Context, FieldResult, ID, Object, Schema, SchemaBuilder, Subscription};
use falcon_core::{
    CameraId, CameraState, EventId, EventPayload, FaceEnrollmentId, FaceIdentityId, RecordingId,
    ZoneConfig,
};
use falcon_db::{
    AudioFilter as DbAudioFilter, AuditLogEntry, Camera as DbCamera,
    DetectionFilter as DbDetectionFilter, FaceEnrollment as DbFaceEnrollment,
    FaceIdentity as DbFaceIdentity, Segment as DbSegment, SegmentWindow,
};
use futures::Stream;
use jiff::{SignedDuration, Timestamp};
use tokio_stream::StreamExt as _;
use tracing::{info, instrument};

use falcon_ingest::{PanTilt, PtzVector};

use crate::auth::User;
use crate::context::{GraphQLContext, require_role, require_user};
use crate::discovery::DiscoveryError;
use crate::error::{ApiError, bad_request, graphql_db_error, not_found};
use crate::ptz::PtzCommandError;
use crate::routes::ClientIp;
use crate::scalars::{
    DateTime, IntoId, parse_camera_id, parse_event_id, parse_face_enrollment_id,
    parse_face_identity_id, parse_recording_id,
};
use crate::types::{
    AddCameraInput, AudioEventOut, AudioFilterInput, AuditEntry, Camera, CameraStateChange,
    DetectionEventOut, DetectionFilterInput, DiscoveredCamera, EnrollFaceInput, FaceIdentity,
    FaceMatch, LiveStream, MeOut, PlaybackGap, PlaybackRecording, PlaybackSegment,
    PlaybackTimeline, PtzAbsoluteMoveInput, PtzContinuousMoveInput, PtzPresetOut,
    PtzRelativeMoveInput, PtzStopInput, Recording, Segment, SegmentWritten, SetCameraZonesInput,
    SystemHealth, UpdateCameraInput, ZoneInput,
};

pub type FalconSchema = Schema<Query, Mutation, SubscriptionRoot>;

pub fn build() -> SchemaBuilder<Query, Mutation, SubscriptionRoot> {
    Schema::build(Query, Mutation, SubscriptionRoot)
}

/// Pagination policy (api/graphql.md Design): every list field defaults to
/// [`DEFAULT_LIMIT`] rows and clamps a larger request down to [`MAX_LIMIT`].
const DEFAULT_LIMIT: u32 = 50;

/// Default listen window for `discoverCameras`. WS-Discovery replies
/// trickle in with no "that's everyone" signal, so this is the whole
/// stopping condition.
const DISCOVERY_DEFAULT_TIMEOUT_SECS: u32 = 4;
/// Hard cap on that window: the probe holds a GraphQL request open for its
/// whole duration, so an operator cannot ask the server to sit there.
const DISCOVERY_MAX_TIMEOUT_SECS: u32 = 30;
const MAX_LIMIT: u32 = 500;

/// Resolve a client-supplied `limit` under the pinned policy: absent → 50,
/// anything above the hard cap → 500 (a large value clamps, it is not an error).
fn clamp_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT)
}

/// Resolve a client-supplied `offset`: absent → 0.
fn resolve_offset(offset: Option<u32>) -> u32 {
    offset.unwrap_or(0)
}

/// Gap tolerance for `playbackTimeline` (api/graphql.md "Historical
/// playback"): a hole between consecutive segments — or between a window
/// bound and the nearest segment — must exceed this to become a
/// `PlaybackGap`, absorbing muxer duration rounding.
const GAP_TOLERANCE_SECONDS: f64 = 1.0;

/// Signed seconds from `a` to `b`, at millisecond resolution.
#[allow(clippy::cast_precision_loss)]
fn seconds_between(a: Timestamp, b: Timestamp) -> f64 {
    b.duration_since(a).as_millis() as f64 / 1000.0
}

/// Wall-clock end of a segment: `started_at + duration_seconds`.
///
/// Total for any row the DB can hand back: a corrupt `duration_seconds`
/// (NaN, infinite, or absurdly large — anything whose addition would
/// overflow the date range) clamps to the segment's start with a warning
/// instead of panicking (panic=abort would take the whole process down for
/// one bad row).
fn segment_end(seg: &DbSegment) -> Timestamp {
    // Durations are small non-negative floats; millisecond rounding matches
    // the gap tolerance's resolution. `as` saturates (NaN → 0), so `millis`
    // is always a well-defined i64.
    #[allow(clippy::cast_possible_truncation)]
    let millis = (seg.duration_seconds * 1000.0).round() as i64;
    seg.started_at
        .checked_add(SignedDuration::from_millis(millis))
        .unwrap_or_else(|_| {
            tracing::warn!(
                segment_id = %seg.id,
                duration_seconds = seg.duration_seconds,
                "corrupt segment duration; clamping segment end to its start"
            );
            seg.started_at
        })
}

/// Compute `PlaybackGap`s over one page of segment rows (already in
/// `started_at ASC` order), per api/graphql.md "Historical playback": gaps
/// between consecutive segments, plus a leading gap when the first segment
/// starts after `from` and a trailing gap when the last ends before `to`,
/// all under [`GAP_TOLERANCE_SECONDS`]. An empty **first** page (offset 0)
/// is one gap spanning the whole window; an empty later page proves nothing
/// about the window and yields no gaps.
fn compute_gaps(
    rows: &[DbSegment],
    from: Timestamp,
    to: Timestamp,
    offset: u32,
) -> Vec<PlaybackGap> {
    let gap = |from: Timestamp, to: Timestamp| PlaybackGap {
        from: from.into(),
        to: to.into(),
        duration_seconds: seconds_between(from, to),
    };
    let mut gaps = Vec::new();
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        if offset == 0 {
            gaps.push(gap(from, to));
        }
        return gaps;
    };
    if seconds_between(from, first.started_at) > GAP_TOLERANCE_SECONDS {
        gaps.push(gap(from, first.started_at));
    }
    for pair in rows.windows(2) {
        if let [prev, next] = pair {
            let prev_end = segment_end(prev);
            if seconds_between(prev_end, next.started_at) > GAP_TOLERANCE_SECONDS {
                gaps.push(gap(prev_end, next.started_at));
            }
        }
    }
    let last_end = segment_end(last);
    if seconds_between(last_end, to) > GAP_TOLERANCE_SECONDS {
        gaps.push(gap(last_end, to));
    }
    gaps
}

/// Validate a camera URL before it is committed: it must parse and carry one
/// of the two schemes the ingest matrix implements (server/wiring.md). The
/// runtime lifecycle hook builds the ingest from this URL right after the DB
/// write, so an unsupported scheme must be refused here — as a `BAD_REQUEST`
/// field error, mirroring config validation's pinned message — rather than
/// poisoning a row the composition root would later fail to start.
fn validate_camera_url(url: &str) -> Result<(), async_graphql::Error> {
    let parsed =
        url::Url::parse(url).map_err(|e| bad_request(format!("invalid camera url: {e}")))?;
    match parsed.scheme() {
        "rtsp" | "synthetic" => Ok(()),
        _ => Err(bad_request("camera.url scheme must be rtsp or synthetic")),
    }
}

// ---------------------------------------------------------------------------
// Zone helpers (api/graphql.md zone surface)
// ---------------------------------------------------------------------------

/// Map the wire shape onto `ZoneConfig`, refusing malformed vertices: the
/// GraphQL type system cannot pin the inner lists to pairs, so this is where
/// `[[0.1], …]` dies with a `BAD_REQUEST` instead of truncating silently.
#[allow(clippy::cast_possible_truncation)]
fn zone_inputs_to_config(zones: Vec<ZoneInput>) -> Result<Vec<ZoneConfig>, async_graphql::Error> {
    zones
        .into_iter()
        .map(|z| {
            let polygon = z
                .polygon
                .iter()
                .map(|vertex| match vertex.as_slice() {
                    [x, y] => Ok([*x, *y]),
                    _ => Err(bad_request(format!(
                        "zone \"{}\": polygon vertices must be [x, y] pairs",
                        z.name
                    ))),
                })
                .collect::<Result<Vec<[f64; 2]>, _>>()?;
            Ok(ZoneConfig {
                name: z.name,
                polygon,
                sensitivity: z.sensitivity.map(|s| s as f32),
            })
        })
        .collect()
}

/// Run exactly the load-time zone validation (`falcon_core`) on
/// mutation-supplied zones, surfacing the same pinned messages as a
/// `BAD_REQUEST` field error — a polygon refused in `falcon.toml` is refused
/// identically over GraphQL (stream/recording.md, configuration.md zone
/// rasterization rule).
fn validate_zone_write(zones: &[ZoneConfig]) -> Result<(), async_graphql::Error> {
    falcon_core::validate_camera_zones(zones).map_err(|e| {
        let message = e
            .message
            .as_ref()
            .map_or_else(|| e.code.to_string(), std::string::ToString::to_string);
        bad_request(message)
    })
}

// ---------------------------------------------------------------------------
// PTZ helpers (api/graphql.md "PTZ", D9)
// ---------------------------------------------------------------------------

/// Validate one optional PTZ axis value against its pinned range
/// (api/graphql.md PTZ): out-of-range — NaN included — is the
/// `BAD_REQUEST`-coded `"ptz: <field> out of range"`, never clamped.
#[allow(clippy::cast_possible_truncation)]
fn ptz_axis(
    field: &'static str,
    value: Option<f64>,
    min: f64,
    max: f64,
) -> Result<Option<f32>, async_graphql::Error> {
    match value {
        None => Ok(None),
        Some(v) if v >= min && v <= max => Ok(Some(v as f32)),
        Some(_) => Err(bad_request(format!("ptz: {field} out of range"))),
    }
}

/// Pan and tilt travel together as ONVIF's one `PanTilt` element, so they
/// must be supplied together or not at all (api/graphql.md PTZ) — defaulting
/// the missing one would reinterpret a camera-control command.
fn ptz_pan_tilt(
    pan: Option<f32>,
    tilt: Option<f32>,
) -> Result<Option<PanTilt>, async_graphql::Error> {
    match (pan, tilt) {
        (None, None) => Ok(None),
        (Some(x), Some(y)) => Ok(Some(PanTilt { x, y })),
        _ => Err(bad_request("ptz: pan and tilt must be supplied together")),
    }
}

/// A move with no axis at all is refused before it reaches the device
/// (api/graphql.md PTZ).
fn ptz_require_axis(vector: &PtzVector) -> Result<(), async_graphql::Error> {
    if vector.is_empty() {
        return Err(bad_request(
            "ptz: at least one of pan, tilt, zoom must be set",
        ));
    }
    Ok(())
}

/// Validate the scalar `speed` argument (`(0.0, 1.0]`) and spread it over
/// exactly the axes the move touches, as ONVIF's optional `Speed` vector.
#[allow(clippy::cast_possible_truncation)]
fn ptz_speed(
    speed: Option<f64>,
    vector: &PtzVector,
) -> Result<Option<PtzVector>, async_graphql::Error> {
    match speed {
        None => Ok(None),
        Some(v) if v > 0.0 && v <= 1.0 => {
            let s = v as f32;
            Ok(Some(PtzVector {
                pan_tilt: vector.pan_tilt.map(|_| PanTilt { x: s, y: s }),
                zoom: vector.zoom.map(|_| s),
            }))
        }
        Some(_) => Err(bad_request("ptz: speed out of range")),
    }
}

/// Validate `timeoutSeconds` (the continuous-move deadman): positive, finite,
/// at most an hour — a deadman measured in hours is a typo, not a request.
fn ptz_timeout(
    timeout_seconds: Option<f64>,
) -> Result<Option<std::time::Duration>, async_graphql::Error> {
    match timeout_seconds {
        None => Ok(None),
        Some(v) if v > 0.0 && v <= 3600.0 => Ok(Some(std::time::Duration::from_secs_f64(v))),
        Some(_) => Err(bad_request("ptz: timeoutSeconds out of range")),
    }
}

/// Map a backend refusal onto the pinned error contract (api/graphql.md
/// PTZ): no-PTZ-capability is `NOT_FOUND`, a device (or transport) rejection
/// is a 500-class `ApiError::Internal`.
fn map_ptz_error(e: PtzCommandError) -> async_graphql::Error {
    match e {
        PtzCommandError::NotSupported(_) => not_found(e.to_string()),
        PtzCommandError::Device(_) => ApiError::Internal(Box::new(e)).into(),
    }
}

/// Parse the camera id and require the row to exist: an unknown `cameraId`
/// is `NOT_FOUND` (api/graphql.md PTZ), indistinguishable in code from a
/// camera without PTZ only in its message.
async fn resolve_ptz_camera(
    gctx: &GraphQLContext,
    camera_id: &ID,
) -> Result<CameraId, async_graphql::Error> {
    let cid = parse_camera_id(camera_id)?;
    if gctx
        .repositories
        .cameras
        .get(cid)
        .await
        .map_err(graphql_db_error)?
        .is_none()
    {
        return Err(not_found("camera not found"));
    }
    Ok(cid)
}

// ---------------------------------------------------------------------------
// Query
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct Query;

#[Object]
impl Query {
    async fn me<'a>(&self, ctx: &Context<'a>) -> Option<MeOut> {
        GraphQLContext::current_user(ctx).map(|u| MeOut {
            sub: u.sub.clone(),
            email: u.email.clone(),
            name: u.name.clone(),
            roles: u.roles.clone(),
        })
    }

    #[instrument(skip(self, ctx))]
    async fn cameras<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Camera>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .cameras
            .list(clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(Camera::from).collect())
    }

    async fn camera<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<Option<Camera>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&id)?;
        Ok(gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .map(Camera::from))
    }

    #[instrument(skip(self, ctx))]
    async fn recordings<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Recording>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        let rows = gctx
            .repositories
            .recordings
            .list_for_camera(cid, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(Recording::from).collect())
    }

    async fn recording<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<Option<Recording>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rid = parse_recording_id(&id)?;
        Ok(gctx
            .repositories
            .recordings
            .get(rid)
            .await
            .map_err(graphql_db_error)?
            .map(Recording::from))
    }

    async fn segments<'a>(
        &self,
        ctx: &Context<'a>,
        recording_id: ID,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Segment>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rid = parse_recording_id(&recording_id)?;
        let rows = gctx
            .repositories
            .segments
            .list_for_recording(rid, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(Segment::from).collect())
    }

    async fn detection_events<'a>(
        &self,
        ctx: &Context<'a>,
        filter: Option<DetectionFilterInput>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<DetectionEventOut>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let f = filter.unwrap_or(DetectionFilterInput {
            camera_id: None,
            label: None,
            since: None,
            until: None,
            only_unacknowledged: None,
        });
        let camera_id: Option<CameraId> = match f.camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let db_filter = DbDetectionFilter {
            camera_id,
            label: f.label,
            since: f.since.map(Timestamp::from),
            until: f.until.map(Timestamp::from),
            only_unacknowledged: f.only_unacknowledged.unwrap_or(false),
        };
        let rows = gctx
            .repositories
            .detections
            .list(&db_filter, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(DetectionEventOut::from).collect())
    }

    /// The `audio_events` twin of `detectionEvents` (api/graphql.md):
    /// default 50/0, clamped to 500; absent filter = match-all; reads
    /// `audio_events` (db/schema.md migration 0005).
    async fn audio_events<'a>(
        &self,
        ctx: &Context<'a>,
        filter: Option<AudioFilterInput>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<AudioEventOut>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let f = filter.unwrap_or_default();
        let camera_id: Option<CameraId> = match f.camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let db_filter = DbAudioFilter {
            camera_id,
            label: f.label,
            since: f.since.map(Timestamp::from),
            until: f.until.map(Timestamp::from),
            only_unacknowledged: f.only_unacknowledged.unwrap_or(false),
        };
        let rows = gctx
            .repositories
            .audio
            .list(&db_filter, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(AudioEventOut::from).collect())
    }

    async fn face_identities<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<FaceIdentity>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .faces
            .list_identities(clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(FaceIdentity::from).collect())
    }

    /// Historical face matches, newest first, filtered by camera **or**
    /// identity ([api/graphql] face surface).
    ///
    /// Until this existed `faceMatches` was a subscription and nothing else,
    /// so a match five minutes old was unreachable unless a client had
    /// happened to be subscribed when it fired -- the rows were written and
    /// never readable. Exactly one of `cameraId`/`identityId` is required:
    /// an unfiltered scan of every match ever recorded is not a query
    /// anyone wants and not one this schema offers.
    async fn face_matches<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
        identity_id: Option<ID>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<FaceMatch>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let (limit, offset) = (clamp_limit(limit), resolve_offset(offset));
        let rows = match (camera_id, identity_id) {
            (Some(_), Some(_)) => {
                return Err(bad_request(
                    "faceMatches: pass cameraId or identityId, not both",
                ));
            }
            (Some(cid), None) => {
                let cid = parse_camera_id(&cid)?;
                gctx.repositories
                    .faces
                    .list_matches_for_camera(cid, limit, offset)
                    .await
            }
            (None, Some(iid)) => {
                let iid = parse_face_identity_id(&iid)?;
                gctx.repositories
                    .faces
                    .list_matches_for_identity(iid, limit, offset)
                    .await
            }
            (None, None) => {
                return Err(bad_request(
                    "faceMatches: one of cameraId or identityId is required",
                ));
            }
        }
        .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(FaceMatch::from).collect())
    }

    /// Probe the local network for ONVIF devices ([api/graphql] discovery,
    /// [stream/onvif] WS-Discovery).
    ///
    /// **Admin-gated**, because it makes the server emit traffic on the
    /// operator's network on request: a query any authenticated user could
    /// fire is a multicast amplifier pointed at the camera VLAN. The
    /// timeout is clamped for the same reason -- an unbounded listen would
    /// hold a request open indefinitely.
    ///
    /// Results are what devices broadcast about themselves and are **not**
    /// enriched with identity or stream URIs; that needs ONVIF credentials
    /// this query has no safe way to obtain (see the `discovery` module).
    /// `falcon discover --toml` does full resolution locally.
    async fn discover_cameras<'a>(
        &self,
        ctx: &Context<'a>,
        timeout_seconds: Option<u32>,
    ) -> FieldResult<Vec<DiscoveredCamera>> {
        require_role(ctx, "admin")?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let seconds = timeout_seconds
            .unwrap_or(DISCOVERY_DEFAULT_TIMEOUT_SECS)
            .clamp(1, DISCOVERY_MAX_TIMEOUT_SECS);
        let devices = gctx
            .discovery
            .discover(std::time::Duration::from_secs(u64::from(seconds)))
            .await
            .map_err(|e| match e {
                DiscoveryError::Unavailable => not_found("discovery is not available"),
                DiscoveryError::Probe(msg) => ApiError::Internal(msg.into()).into(),
            })?;
        Ok(devices.into_iter().map(DiscoveredCamera::from).collect())
    }

    async fn live_stream<'a>(&self, ctx: &Context<'a>, camera_id: ID) -> FieldResult<LiveStream> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        let origin = gctx.public_origin.as_str().trim_end_matches('/');
        Ok(LiveStream {
            camera_id: cid.into_id(),
            master_url: format!("{origin}/streams/{cid}/master.m3u8"),
            playlist_url: format!("{origin}/streams/{cid}/playlist.m3u8"),
        })
    }

    /// Historical playback (api/graphql.md "Historical playback"): what
    /// footage exists for a camera in `[from, to)`, where the recording
    /// boundaries are, and where the holes are — grouped and gap-derived
    /// server-side (D7), paged through the shared pagination helpers (D1).
    #[instrument(skip(self, ctx))]
    async fn playback_timeline<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
        from: DateTime,
        to: DateTime,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<PlaybackTimeline> {
        let (from, to) = (Timestamp::from(from), Timestamp::from(to));
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        if from >= to {
            return Err(bad_request("invalid range: from must be before to"));
        }
        let limit = clamp_limit(limit);
        let offset = resolve_offset(offset);
        // started_at ∈ [from, to), ascending — a timeline is read
        // left-to-right, unlike the event lists.
        let rows = gctx
            .repositories
            .segments
            .list_for_camera_in_window(cid, SegmentWindow { from, to }, limit, offset)
            .await
            .map_err(graphql_db_error)?;
        let has_more = rows.len() == limit as usize;
        let segment_count = rows.len() as u64;
        let gaps = compute_gaps(&rows, from, to, offset);

        // Group the page by recording in first-appearance (chronological)
        // order; segments within a group are reported in sequence order.
        let mut order: Vec<RecordingId> = Vec::new();
        let mut by_recording: std::collections::HashMap<RecordingId, Vec<PlaybackSegment>> =
            std::collections::HashMap::new();
        for row in &rows {
            let group = by_recording.entry(row.recording_id).or_default();
            if group.is_empty() {
                order.push(row.recording_id);
            }
            group.push(PlaybackSegment::from(row));
        }
        let mut recordings = Vec::with_capacity(order.len());
        for rid in order {
            // A recording deleted between the two reads (a retention race)
            // took its segments with it (FK cascade); the group is omitted
            // rather than fabricated.
            let Some(rec) = gctx
                .repositories
                .recordings
                .get(rid)
                .await
                .map_err(graphql_db_error)?
            else {
                continue;
            };
            let mut segments = by_recording.remove(&rid).unwrap_or_default();
            segments.sort_by_key(|s| s.sequence);
            recordings.push(PlaybackRecording {
                recording_id: rid.into_id(),
                started_at: rec.started_at.into(),
                ended_at: rec.ended_at.map(DateTime::from),
                status: rec.status.into(),
                segments,
            });
        }

        // The VOD playlist for the REQUESTED window (not the page) — string
        // assembly on public_origin only (A3); the route's path and query
        // grammar are owned by stream/hls.md. `Z`-suffixed RFC 3339 keeps the
        // URL free of `+`, which query decoding would eat as a space.
        let origin = gctx.public_origin.as_str().trim_end_matches('/');
        let vod_playlist_url =
            format!("{origin}/streams/{cid}/vod.m3u8?start={from:.3}&end={to:.3}");

        Ok(PlaybackTimeline {
            camera_id: cid.into_id(),
            from: from.into(),
            to: to.into(),
            recordings,
            gaps,
            segment_count,
            has_more,
            vod_playlist_url,
        })
    }

    /// The camera's device-side PTZ presets, read over ONVIF (api/graphql.md
    /// PTZ). Not paginated: the device returns a fixed small set. Unknown
    /// camera, no ONVIF endpoint, or no PTZ service is `NOT_FOUND`.
    async fn ptz_presets<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
    ) -> FieldResult<Vec<PtzPresetOut>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &camera_id).await?;
        let presets = gctx.ptz.presets(cid).await.map_err(map_ptz_error)?;
        Ok(presets.into_iter().map(PtzPresetOut::from).collect())
    }

    async fn system_health<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<SystemHealth>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .system_events
            .list(None, None, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(SystemHealth::from_row).collect())
    }

    async fn audit_log<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<AuditEntry>> {
        require_role(ctx, "admin")?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .audit
            .list(None, None, clamp_limit(limit), resolve_offset(offset))
            .await
            .map_err(graphql_db_error)?;
        Ok(rows.into_iter().map(AuditEntry::from).collect())
    }
}

// ---------------------------------------------------------------------------
// Mutation
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct Mutation;

#[Object]
impl Mutation {
    #[instrument(skip(self, ctx, input), fields(name = %input.name))]
    async fn add_camera<'a>(
        &self,
        ctx: &Context<'a>,
        input: AddCameraInput,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        validate_camera_url(&input.url)?;
        let now = Timestamp::now();
        let cam = DbCamera {
            id: CameraId::new(),
            name: input.name.clone(),
            url: input.url.clone(),
            transport: input.transport.unwrap_or_else(|| "tcp".to_string()),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        };
        gctx.repositories
            .cameras
            .create(&cam)
            .await
            .map_err(graphql_db_error)?;
        // Start the camera's supervised chain live (server/wiring.md runtime
        // lifecycle). A failure to start is a mutation error, not a process
        // failure: compensate by deleting the just-created row so a restart
        // cannot resurrect a camera that never ran.
        if let Err(e) = gctx.camera_lifecycle.camera_added(&cam).await {
            if let Err(del) = gctx.repositories.cameras.delete(cam.id).await {
                tracing::warn!(camera_id = %cam.id, error = %del,
                    "failed to roll back camera row after chain start failure");
            }
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to start: {e}"
            )));
        }
        record_audit(
            ctx,
            user,
            "camera.create",
            "camera",
            Some(cam.id.to_string()),
        )
        .await;
        info!(camera_id = %cam.id, "camera added");
        Ok(cam.into())
    }

    async fn update_camera<'a>(
        &self,
        ctx: &Context<'a>,
        input: UpdateCameraInput,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&input.id)?;
        let mut cam = gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .ok_or_else(|| not_found("camera not found"))?;
        if let Some(name) = input.name {
            cam.name = name;
        }
        if let Some(url) = input.url {
            validate_camera_url(&url)?;
            cam.url = url;
        }
        cam.updated_at = Timestamp::now();
        gctx.repositories
            .cameras
            .update(&cam)
            .await
            .map_err(graphql_db_error)?;
        // Teardown-then-rebuild of the running chain from the updated row
        // (server/wiring.md runtime lifecycle). The URL scheme was validated
        // above, so a rebuild failure is pathological; it surfaces as a field
        // error with the row already updated — the next restart (or a retried
        // mutation) rebuilds from the committed row. The audit entry is
        // written first either way: the DB write committed, and a hook
        // failure must never erase the forensic record of it.
        let hook = gctx.camera_lifecycle.camera_updated(&cam).await;
        record_audit(ctx, user, "camera.update", "camera", Some(cid.to_string())).await;
        if let Err(e) = hook {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to rebuild: {e}"
            )));
        }
        Ok(cam.into())
    }

    async fn remove_camera<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&id)?;
        gctx.repositories
            .cameras
            .delete(cid)
            .await
            .map_err(graphql_db_error)?;
        // Tear the chain down live: cancel, await, release resources
        // (server/wiring.md runtime lifecycle). Removing a camera with no
        // running chain is a no-op inside the hook. The audit entry is
        // written first either way: the delete committed, and a hook failure
        // must never erase the forensic record of it.
        let hook = gctx.camera_lifecycle.camera_removed(cid).await;
        record_audit(ctx, user, "camera.delete", "camera", Some(cid.to_string())).await;
        if let Err(e) = hook {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to stop: {e}"
            )));
        }
        Ok(true)
    }

    async fn enroll_face<'a>(
        &self,
        ctx: &Context<'a>,
        input: EnrollFaceInput,
    ) -> FieldResult<FaceIdentity> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let now = Timestamp::now();
        let identity_id = match input.identity_id {
            Some(id) => {
                let parsed = parse_face_identity_id(&id)?;
                let existing = gctx
                    .repositories
                    .faces
                    .get_identity(parsed)
                    .await
                    .map_err(graphql_db_error)?;
                if existing.is_none() {
                    return Err(not_found("identity not found"));
                }
                parsed
            }
            None => {
                let identity = DbFaceIdentity {
                    id: FaceIdentityId::new(),
                    name: input.name.clone(),
                    description: None,
                    created_at: now,
                    updated_at: now,
                };
                gctx.repositories
                    .faces
                    .create_identity(&identity)
                    .await
                    .map_err(graphql_db_error)?;
                identity.id
            }
        };
        let enrollment = DbFaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id,
            embedding: input.embedding,
            source_storage_key: None,
            created_at: now,
        };
        gctx.repositories
            .faces
            .add_enrollment(&enrollment)
            .await
            .map_err(graphql_db_error)?;
        // Make the new enrollment visible to matching immediately, without
        // waiting for the periodic safety-net refresh (cv/face.md freshness
        // contract). A refresh failure is logged, not surfaced: the enrollment
        // is already committed and the periodic task will retry.
        refresh_matcher(gctx, "enroll_face").await;
        record_audit(
            ctx,
            user,
            "face.enroll",
            "face_identity",
            Some(identity_id.to_string()),
        )
        .await;
        let identity = gctx
            .repositories
            .faces
            .get_identity(identity_id)
            .await
            .map_err(graphql_db_error)?
            .ok_or_else(|| async_graphql::Error::new("identity vanished after enroll"))?;
        Ok(identity.into())
    }

    async fn delete_face_identity<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let fid = parse_face_identity_id(&id)?;
        gctx.repositories
            .faces
            .delete_identity(fid)
            .await
            .map_err(graphql_db_error)?;
        // Drop the deleted identity's enrollments from the live index so it
        // stops matching immediately (cv/face.md freshness contract).
        refresh_matcher(gctx, "delete_face_identity").await;
        record_audit(
            ctx,
            user,
            "face.delete",
            "face_identity",
            Some(fid.to_string()),
        )
        .await;
        Ok(true)
    }

    /// Rename a face identity, optionally replacing its description.
    ///
    /// The embeddings are untouched, so the live matcher index needs no
    /// refresh -- only the label a match reports changes. `description` is
    /// a full replacement rather than a patch: `null` clears it, matching
    /// the repository's own signature rather than inventing a
    /// leave-unchanged sentinel the storage layer does not have.
    async fn rename_face_identity<'a>(
        &self,
        ctx: &Context<'a>,
        id: ID,
        name: String,
        description: Option<String>,
    ) -> FieldResult<FaceIdentity> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let fid = parse_face_identity_id(&id)?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(bad_request("renameFaceIdentity: name must not be empty"));
        }
        gctx.repositories
            .faces
            .rename_identity(fid, name, description)
            .await
            .map_err(graphql_db_error)?;
        record_audit(
            ctx,
            user,
            "face.rename",
            "face_identity",
            Some(fid.to_string()),
        )
        .await;
        let row = gctx
            .repositories
            .faces
            .get_identity(fid)
            .await
            .map_err(graphql_db_error)?
            .ok_or_else(|| not_found("face identity not found"))?;
        Ok(FaceIdentity::from(row))
    }

    /// Delete a single enrollment, leaving its identity in place.
    ///
    /// The narrower counterpart to `deleteFaceIdentity`: dropping one bad
    /// enrollment -- a mis-cropped face poisoning the identity's matches --
    /// should not require deleting the person and re-enrolling them. The
    /// live matcher index is refreshed, since a removed embedding must stop
    /// matching immediately (cv/face.md freshness contract).
    ///
    /// **Match history survives.** This corrects future matching; it is not
    /// an erasure operation. The matches this enrollment already produced
    /// stay queryable through `faceMatches`, keeping a now-dangling
    /// `enrollmentId` exactly as a match keeps a `segmentId` whose footage
    /// retention has since deleted (db/schema.md 0008). Erasing a person's
    /// recorded appearances is `deleteFaceIdentity`, asked for deliberately.
    async fn delete_face_enrollment<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let eid = parse_face_enrollment_id(&id)?;
        gctx.repositories
            .faces
            .delete_enrollment(eid)
            .await
            .map_err(graphql_db_error)?;
        refresh_matcher(gctx, "delete_face_enrollment").await;
        record_audit(
            ctx,
            user,
            "face.enrollment.delete",
            "face_enrollment",
            Some(eid.to_string()),
        )
        .await;
        Ok(true)
    }

    // -- Zones (api/graphql.md zone surface) --------------------------------

    /// Replace the camera's motion zones with `input.zones`, persisted as
    /// the `zones_json` override (authoritative over the config file —
    /// stream/recording.md precedence rule) and applied to the running
    /// camera through the lifecycle rebuild hook (a recording boundary).
    /// Validation is exactly the config loader's: same rules, same pinned
    /// messages, including the empty-mask rasterization error at the
    /// 320x180 analysis resolution.
    async fn set_camera_zones<'a>(
        &self,
        ctx: &Context<'a>,
        input: SetCameraZonesInput,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&input.camera_id)?;
        if gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .is_none()
        {
            return Err(not_found("camera not found"));
        }
        let zones = zone_inputs_to_config(input.zones)?;
        validate_zone_write(&zones)?;
        gctx.repositories
            .cameras
            .set_zones(cid, Some(zones))
            .await
            .map_err(graphql_db_error)?;
        // Rebuild the running chain from the committed override
        // (server/wiring.md runtime lifecycle). The zones are already
        // persisted: a rebuild failure surfaces as a field error and the
        // next restart (or retried mutation) applies them. The audit entry
        // is written first either way: the write committed, and a hook
        // failure must never erase the forensic record of it.
        let hook = gctx.camera_lifecycle.camera_zones_changed(cid).await;
        record_audit(ctx, user, "camera.zones", "camera", Some(cid.to_string())).await;
        if let Err(e) = hook {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to apply zones: {e}"
            )));
        }
        let cam = gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .ok_or_else(|| not_found("camera not found"))?;
        Ok(cam.into())
    }

    /// Clear the `zones_json` override: the camera's zones return to
    /// config-managed (the config file's `cameras.<label>.zones`, or none),
    /// applied to the running camera through the same rebuild hook.
    async fn clear_camera_zones<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        if gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .is_none()
        {
            return Err(not_found("camera not found"));
        }
        gctx.repositories
            .cameras
            .set_zones(cid, None)
            .await
            .map_err(graphql_db_error)?;
        // Audit-before-hook-error, exactly like `setCameraZones`: the clear
        // committed, so its forensic record survives a rebuild failure.
        let hook = gctx.camera_lifecycle.camera_zones_changed(cid).await;
        record_audit(ctx, user, "camera.zones", "camera", Some(cid.to_string())).await;
        if let Err(e) = hook {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to apply zones: {e}"
            )));
        }
        let cam = gctx
            .repositories
            .cameras
            .get(cid)
            .await
            .map_err(graphql_db_error)?
            .ok_or_else(|| not_found("camera not found"))?;
        Ok(cam.into())
    }

    // -- PTZ (api/graphql.md "PTZ", D9) -------------------------------------
    //
    // Every mutation is admin-gated (camera motion changes what the system
    // can see), fire-and-forget against the device (`true` = the device
    // accepted the command), and audit-logged. Inputs are normalized ONVIF
    // coordinates; out-of-range values are refused, never clamped.

    /// Start continuous motion at the given normalized velocities until
    /// `ptzStop` or the device-enforced deadman.
    async fn ptz_continuous_move<'a>(
        &self,
        ctx: &Context<'a>,
        input: PtzContinuousMoveInput,
    ) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &input.camera_id).await?;
        let velocity = PtzVector {
            pan_tilt: ptz_pan_tilt(
                ptz_axis("pan", input.pan, -1.0, 1.0)?,
                ptz_axis("tilt", input.tilt, -1.0, 1.0)?,
            )?,
            zoom: ptz_axis("zoom", input.zoom, -1.0, 1.0)?,
        };
        ptz_require_axis(&velocity)?;
        let timeout = ptz_timeout(input.timeout_seconds)?;
        gctx.ptz
            .continuous_move(cid, velocity, timeout)
            .await
            .map_err(map_ptz_error)?;
        record_audit(ctx, user, "ptz.move", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    /// Halt pan/tilt and/or zoom motion (both by default).
    async fn ptz_stop<'a>(&self, ctx: &Context<'a>, input: PtzStopInput) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &input.camera_id).await?;
        gctx.ptz
            .stop(
                cid,
                input.pan_tilt.unwrap_or(true),
                input.zoom.unwrap_or(true),
            )
            .await
            .map_err(map_ptz_error)?;
        record_audit(ctx, user, "ptz.stop", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    /// Move to a position in the device's normalized space (zoom position in
    /// `[0.0, 1.0]`).
    async fn ptz_absolute_move<'a>(
        &self,
        ctx: &Context<'a>,
        input: PtzAbsoluteMoveInput,
    ) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &input.camera_id).await?;
        let position = PtzVector {
            pan_tilt: ptz_pan_tilt(
                ptz_axis("pan", input.pan, -1.0, 1.0)?,
                ptz_axis("tilt", input.tilt, -1.0, 1.0)?,
            )?,
            zoom: ptz_axis("zoom", input.zoom, 0.0, 1.0)?,
        };
        ptz_require_axis(&position)?;
        let speed = ptz_speed(input.speed, &position)?;
        gctx.ptz
            .absolute_move(cid, position, speed)
            .await
            .map_err(map_ptz_error)?;
        record_audit(ctx, user, "ptz.move", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    /// Move by a normalized translation from the current position.
    async fn ptz_relative_move<'a>(
        &self,
        ctx: &Context<'a>,
        input: PtzRelativeMoveInput,
    ) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &input.camera_id).await?;
        let translation = PtzVector {
            pan_tilt: ptz_pan_tilt(
                ptz_axis("pan", input.pan, -1.0, 1.0)?,
                ptz_axis("tilt", input.tilt, -1.0, 1.0)?,
            )?,
            zoom: ptz_axis("zoom", input.zoom, -1.0, 1.0)?,
        };
        ptz_require_axis(&translation)?;
        let speed = ptz_speed(input.speed, &translation)?;
        gctx.ptz
            .relative_move(cid, translation, speed)
            .await
            .map_err(map_ptz_error)?;
        record_audit(ctx, user, "ptz.move", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    /// Recall a preset enumerated by `ptzPresets`, by its opaque device
    /// token.
    async fn ptz_goto_preset<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
        preset_token: String,
    ) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = resolve_ptz_camera(gctx, &camera_id).await?;
        gctx.ptz
            .goto_preset(cid, &preset_token)
            .await
            .map_err(map_ptz_error)?;
        record_audit(ctx, user, "ptz.preset", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    async fn acknowledge_detection<'a>(
        &self,
        ctx: &Context<'a>,
        event_id: ID,
    ) -> FieldResult<bool> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let eid = parse_event_id(&event_id)?;
        gctx.repositories
            .detections
            .acknowledge(eid, Timestamp::now())
            .await
            .map_err(graphql_db_error)?;
        Ok(true)
    }

    /// The `audio_events` twin of `acknowledgeDetection` (api/graphql.md):
    /// sets `acknowledged_at = now`, no audit entry, same deferred-write
    /// `NOT_FOUND` caveat for rows still queued during a DB outage.
    async fn acknowledge_audio_event<'a>(
        &self,
        ctx: &Context<'a>,
        event_id: ID,
    ) -> FieldResult<bool> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let eid = parse_event_id(&event_id)?;
        gctx.repositories
            .audio
            .acknowledge(eid, Timestamp::now())
            .await
            .map_err(graphql_db_error)?;
        Ok(true)
    }
}

/// Refresh the face-match index from the DB after an enrollment mutation.
/// Best-effort: a failure is logged and swallowed because the mutation's DB
/// write has already committed and the periodic safety-net refresh
/// (server/wiring.md) will reconcile within one interval.
async fn refresh_matcher(gctx: &GraphQLContext, trigger: &str) {
    if let Err(e) = gctx.matcher.refresh().await {
        tracing::warn!(error = %e, trigger, "face matcher refresh after mutation failed");
    }
}

/// Write one audit entry for an admin mutation. The request's resolved
/// client IP — when the HTTP layer established one via the trusted-proxy
/// allowlist ([api/http]) — is recorded in `details_json` as `"client_ip"`;
/// it is omitted for a subscription-borne mutation, a unit test, or an
/// unestablished IP (api/graphql.md). Warn-only: a failed insert never fails
/// the mutation (api/graphql.md D2).
async fn record_audit(
    ctx: &Context<'_>,
    user: &User,
    action: &str,
    resource: &str,
    resource_id: Option<String>,
) {
    let gctx = ctx.data_unchecked::<GraphQLContext>();
    let details = ctx
        .data_opt::<ClientIp>()
        .map(|ip| serde_json::json!({ "client_ip": ip.to_string() }));
    let entry = AuditLogEntry {
        id: EventId::new(),
        occurred_at: Timestamp::now(),
        actor: format!("user:{}", user.sub),
        action: action.into(),
        resource: resource.into(),
        resource_id,
        details,
    };
    if let Err(e) = gctx.repositories.audit.record(&entry).await {
        tracing::warn!(error = %e, "audit log insert failed");
    }
}

// ---------------------------------------------------------------------------
// Subscription
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct SubscriptionRoot;

#[Subscription]
impl SubscriptionRoot {
    async fn detection_events<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = DetectionEventOut>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::DetectionEvent(d) if camera_filter.is_none_or(|c| c == d.camera_id) => {
                Some(DetectionEventOut::from_event(evt.id, evt.at, d))
            }
            _ => None,
        }))
    }

    /// Live sound events (api/graphql.md subscriptions): same per-camera
    /// filter convention as `detectionEvents` — absent arg = all cameras.
    async fn audio_events<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = AudioEventOut>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::AudioEvent(a) if camera_filter.is_none_or(|c| c == a.camera_id) => {
                Some(AudioEventOut::from_event(evt.id, evt.at, a))
            }
            _ => None,
        }))
    }

    async fn face_matches<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = FaceMatch>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::FaceMatchEvent(m) if camera_filter.is_none_or(|c| c == m.camera_id) => {
                Some(FaceMatch::from_event(evt.id, evt.at, m))
            }
            _ => None,
        }))
    }

    async fn camera_state_changed<'a>(
        &self,
        ctx: &Context<'a>,
    ) -> FieldResult<impl Stream<Item = CameraStateChange>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(|evt| match evt.payload {
            EventPayload::CameraStateChanged(c) => Some(CameraStateChange::from_event(evt.at, c)),
            _ => None,
        }))
    }

    async fn segments_written<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = SegmentWritten>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::SegmentWritten(s) if camera_filter.is_none_or(|c| c == s.camera_id) => {
                Some(SegmentWritten::from(s))
            }
            _ => None,
        }))
    }

    async fn system_health<'a>(
        &self,
        ctx: &Context<'a>,
    ) -> FieldResult<impl Stream<Item = SystemHealth>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(|evt| match evt.payload {
            EventPayload::SystemHealth(s) => Some(SystemHealth::from_event(evt.at, s)),
            _ => None,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{CameraId, RecordingId, SegmentId};

    use super::*;

    fn seg(started_at: Timestamp, duration_seconds: f64) -> DbSegment {
        DbSegment {
            id: SegmentId::new(),
            recording_id: RecordingId::new(),
            camera_id: CameraId::new(),
            sequence: 0,
            started_at,
            duration_seconds,
            size_bytes: 1,
            storage_key: "k".into(),
            content_type: "video/mp4".into(),
            is_keyframe_aligned: true,
        }
    }

    /// A corrupt `duration_seconds` (NaN, ±infinity, or a value whose date
    /// addition would overflow) must never panic — panic=abort would kill
    /// the process for one bad row. The end clamps to the segment's start.
    #[test]
    fn segment_end_is_total_over_corrupt_durations() {
        let start = Timestamp::now();
        for corrupt in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.0e300] {
            assert_eq!(segment_end(&seg(start, corrupt)), start, "{corrupt}");
        }
        // Sane rows keep the exact arithmetic.
        let end = segment_end(&seg(start, 2.5));
        assert_eq!(
            end.duration_since(start),
            jiff::SignedDuration::from_millis(2500)
        );
    }

    /// `compute_gaps` stays panic-free (and produces a bounded answer) when
    /// a page contains a corrupt-duration row.
    #[test]
    fn compute_gaps_survives_a_corrupt_row() {
        let from = Timestamp::now();
        let to = from + jiff::SignedDuration::from_secs(60);
        let rows = vec![
            seg(from, f64::INFINITY),
            seg(from + jiff::SignedDuration::from_secs(30), 2.0),
        ];
        let gaps = compute_gaps(&rows, from, to, 0);
        // Corrupt row clamps to zero duration: one gap to the next segment,
        // one trailing gap to the window end.
        assert_eq!(gaps.len(), 2);
        assert_eq!(gaps[0].from.0, from);
    }
}
