//! Playback of recorded footage: the playlist of a span, and its segments.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use falcon_core::{CameraId, RecordingId};
use jiff::Timestamp;
use tracing::{error, warn};

use super::{HlsRegistry, INIT, PLAYLIST, SEGMENT, Token, media};

/// Maximum `end − start` span a single VOD playlist may cover, in seconds
/// (6 hours — stream/hls.md "Maximum span"). A request exceeding it is a 400
/// with [`vod_span_rejection_message`]'s pinned text, never a silent
/// truncation.
pub(super) const VOD_MAX_SPAN_SECONDS: i64 = 21_600;

/// Pinned 400 body for an over-long VOD range (stream/hls.md "Maximum span").
fn vod_span_rejection_message() -> String {
    format!("vod range exceeds maximum span of {VOD_MAX_SPAN_SECONDS} seconds")
}

/// Query for `vod.m3u8`. Both parameters are required RFC 3339 instants with
/// an explicit offset, bounding the half-open `[start, end)` range the
/// playlist covers (stream/hls.md "Time-range VOD playlists").
#[derive(Debug, serde::Deserialize)]
pub(super) struct VodQuery {
    start: String,
    end: String,
}

pub(super) async fn vod_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
    Query(query): Query<VodQuery>,
    Query(token): Query<Token>,
) -> Response {
    // Unknown camera → 404, kept distinct from the empty-range 200: "no such
    // camera" and "nothing recorded then" are different answers.
    let Some(assembler) = registry.get(camera_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // RFC 3339 with an explicit offset; anything else is a 400.
    let parse = |name: &str, value: &str| {
        value
            .parse::<Timestamp>()
            .map_err(|e| format!("invalid {name}: {e}"))
    };
    let start = match parse("start", &query.start) {
        Ok(t) => t,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    let end = match parse("end", &query.end) {
        Ok(t) => t,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    if start >= end {
        return (
            StatusCode::BAD_REQUEST,
            "invalid range: start must be before end",
        )
            .into_response();
    }
    // Over-long ranges are refused with the pinned message, never silently
    // truncated (stream/hls.md "Maximum span").
    if end.duration_since(start) > jiff::SignedDuration::from_secs(VOD_MAX_SPAN_SECONDS) {
        return (StatusCode::BAD_REQUEST, vod_span_rejection_message()).into_response();
    }
    match assembler.recorded.vod_playlist(start, end).await {
        Ok(body) => media(PLAYLIST, "private, max-age=60", token.sign(body)),
        Err(e) => {
            error!(%camera_id, error = %e, "vod playlist generation failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The recording an init segment or a segment belongs to.
#[derive(Debug, Default, serde::Deserialize)]
pub(super) struct RecordingQuery {
    rec: Option<String>,
}

impl RecordingQuery {
    /// Missing or unparseable is a recording nobody knows.
    fn id(&self) -> Result<RecordingId, StatusCode> {
        self.rec
            .as_deref()
            .and_then(|rec| rec.parse().ok())
            .ok_or(StatusCode::NOT_FOUND)
    }
}

pub(super) async fn init_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
    Query(query): Query<RecordingQuery>,
) -> Result<Response, StatusCode> {
    let recording_id = query.id()?;
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    match assembler.recorded.init_bytes_for(recording_id).await {
        Ok(Some(bytes)) => Ok(media(INIT, "private, max-age=86400", bytes)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            error!(%e, "init segment fetch failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn segment_handler(
    State(registry): State<HlsRegistry>,
    Path((camera_id, file)): Path<(CameraId, String)>,
    Query(query): Query<RecordingQuery>,
) -> Result<Response, StatusCode> {
    let sequence: u64 = file
        .strip_suffix(".m4s")
        .and_then(|s| s.parse().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let recording_id = query.id()?;
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    match assembler
        .recorded
        .segment_bytes(recording_id, sequence)
        .await
    {
        Ok(Some(bytes)) => Ok(media(SEGMENT, "private, max-age=3600", bytes)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            warn!(%camera_id, %sequence, error = %e, "segment fetch failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
