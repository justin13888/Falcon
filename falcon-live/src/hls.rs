//! The HLS routes, under `/streams/{camera_id}` (stream/hls.md "Routes").
//!
//! Live view, from memory ([`crate::live`]); `{stream}` is `sub` or `main`:
//! - `live/{stream}/master.m3u8` and `live/{stream}/playlist.m3u8`
//! - `live/{stream}/init/{epoch}.mp4`
//! - `live/{stream}/segments/{msn}.m4s`
//! - `live/{stream}/parts/{msn}.{index}.m4s`
//!
//! Recorded footage, from storage ([`crate::recorded`]); segment sequences
//! restart at 0 per recording, so `rec` is required (stream/hls.md D8):
//! - `vod.m3u8?start=<RFC 3339>&end=<RFC 3339>`
//! - `init.m4s?rec=<recording_id>`
//! - `segments/{sequence}.m4s?rec=<recording_id>`
//!
//! The server admits a request by its `token` parameter before it reaches
//! these routes. A playlist repeats the parameter on every URI it names, as
//! a player resolves those without the playlist's own query.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use dashmap::DashMap;
use falcon_core::{CameraId, RecordingId};
use jiff::Timestamp;
use metrics::counter;
use tracing::{error, warn};

use crate::cache::FragmentCache;
use crate::live::{LiveStream, Reload, StreamKind};
use crate::recorded::RecordedHls;

const PLAYLIST: &str = "application/vnd.apple.mpegurl";
const SEGMENT: &str = "video/iso.segment";
const INIT: &str = "video/mp4";

/// Live playlists change by the second, and live media is gone within a few
/// segments: nothing for a cache to keep.
const LIVE_CACHING: &str = "no-store";

/// Codec advertised in a master playlist whose init segment does not parse.
/// H.264 baseline, level 3.1 — the safe common denominator most players
/// accept. An *unknown* codec always falls back here, never to
/// [`HEVC_FALLBACK_CODEC`]: advertising HEVC to a client that cannot decode
/// it is worse than advertising H.264 to one that can (stream/hls.md D7).
const FALLBACK_CODEC: &str = "avc1.42001f";
/// Codec advertised when the init segment is *known* to be HEVC (its sample
/// entry is `hvc1`) but its `hvcC` is unparsable: HEVC Main profile, main
/// tier, level 3.1 (stream/hls.md, pinned fallback constant).
const HEVC_FALLBACK_CODEC: &str = "hvc1.1.6.L93.B0";
/// Bandwidth advertised alongside the fallback codec strings when the real
/// resolution is unknown.
const FALLBACK_BANDWIDTH: u64 = 2_000_000;

/// Maximum `end − start` span a single VOD playlist may cover, in seconds
/// (6 hours — stream/hls.md "Maximum span"). A request exceeding it is a 400
/// with [`vod_span_rejection_message`]'s pinned text, never a silent
/// truncation.
const VOD_MAX_SPAN_SECONDS: i64 = 21_600;

/// Pinned 400 body for an over-long VOD range (stream/hls.md "Maximum span").
fn vod_span_rejection_message() -> String {
    format!("vod range exceeds maximum span of {VOD_MAX_SPAN_SECONDS} seconds")
}

/// Everything one camera serves over HLS.
#[derive(Debug)]
pub struct HlsAssembler {
    camera_id: CameraId,
    recorded: RecordedHls,
    main: Option<Arc<LiveStream>>,
    sub: Option<Arc<LiveStream>>,
}

impl HlsAssembler {
    /// A camera with recorded footage and no live streams yet.
    #[must_use]
    pub fn new(camera_id: CameraId, recorded: RecordedHls) -> Self {
        Self {
            camera_id,
            recorded,
            main: None,
            sub: None,
        }
    }

    /// Serve `stream` as the camera's `kind`.
    #[must_use]
    pub fn with_live(mut self, kind: StreamKind, stream: Arc<LiveStream>) -> Self {
        match kind {
            StreamKind::Main => self.main = Some(stream),
            StreamKind::Sub => self.sub = Some(stream),
        }
        self
    }

    fn live(&self, kind: StreamKind) -> Option<&Arc<LiveStream>> {
        match kind {
            StreamKind::Main => self.main.as_ref(),
            StreamKind::Sub => self.sub.as_ref(),
        }
    }
}

/// Registry of HLS assemblers, keyed by camera id. Used as axum state.
#[derive(Clone)]
pub struct HlsRegistry {
    cameras: Arc<DashMap<CameraId, Arc<HlsAssembler>>>,
    cache: Arc<FragmentCache>,
}

impl std::fmt::Debug for HlsRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsRegistry")
            .field("cameras", &self.cameras.len())
            .finish_non_exhaustive()
    }
}

impl HlsRegistry {
    /// A registry whose cameras share a cache of at most `cache_bytes` of
    /// decrypted recorded footage.
    #[must_use]
    pub fn new(cache_bytes: usize) -> Self {
        Self {
            cameras: Arc::new(DashMap::new()),
            cache: Arc::new(FragmentCache::new(cache_bytes)),
        }
    }

    /// The cache its cameras' [`RecordedHls`] share.
    #[must_use]
    pub fn cache(&self) -> Arc<FragmentCache> {
        self.cache.clone()
    }

    pub fn register(&self, assembler: Arc<HlsAssembler>) {
        self.cameras.insert(assembler.camera_id, assembler);
    }

    /// Remove a camera's assembler (runtime camera removal,
    /// server/wiring.md runtime lifecycle). Subsequent `/streams/{id}/*`
    /// requests 404; returns the assembler if one was registered.
    pub fn deregister(&self, camera_id: CameraId) -> Option<Arc<HlsAssembler>> {
        self.cameras
            .remove(&camera_id)
            .map(|(_, assembler)| assembler)
    }

    pub fn get(&self, camera_id: CameraId) -> Option<Arc<HlsAssembler>> {
        self.cameras.get(&camera_id).map(|r| r.clone())
    }

    fn live(&self, camera_id: CameraId, stream: &str) -> Result<Arc<LiveStream>, StatusCode> {
        StreamKind::parse(stream)
            .and_then(|kind| self.get(camera_id)?.live(kind).cloned())
            .ok_or(StatusCode::NOT_FOUND)
    }

    /// Build an axum router with all HLS routes mounted under `/streams`.
    /// Note: axum 0.8 disallows a literal suffix after a path parameter, so
    /// a route captures `{file}` and the handler parses its extension.
    pub fn router(self) -> Router {
        let live = Router::new()
            .route("/master.m3u8", get(live_master))
            .route("/playlist.m3u8", get(live_playlist))
            .route("/init/{file}", get(live_init))
            .route("/segments/{file}", get(live_segment))
            .route("/parts/{file}", get(live_part));
        Router::new()
            .nest("/streams/{camera_id}/live/{stream}", live)
            .route("/streams/{camera_id}/vod.m3u8", get(vod_handler))
            .route("/streams/{camera_id}/init.m4s", get(init_handler))
            .route("/streams/{camera_id}/segments/{file}", get(segment_handler))
            .with_state(self)
    }
}

fn media(content_type: &'static str, caching: &'static str, body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, caching),
        ],
        body,
    )
        .into_response()
}

/// The answer when media did not arrive in time: a player retries a 503,
/// where a stale playlist would read as "never" (RFC 8216bis §6.2.5.2).
fn not_yet() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "1")],
        "the stream has not produced this media yet",
    )
        .into_response()
}

/// The stream token a request was admitted with.
#[derive(Debug, Default, serde::Deserialize)]
struct Token {
    token: Option<String>,
}

impl Token {
    /// `playlist` with the token on every URI it names. A token that is not
    /// plain URL characters is none Falcon issued, and is left out.
    fn sign(&self, playlist: String) -> String {
        let plain = |t: &&String| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        };
        let Some(token) = self.token.as_ref().filter(plain) else {
            return playlist;
        };
        let signed = |uri: &str| {
            let separator = if uri.contains('?') { '&' } else { '?' };
            format!("{uri}{separator}token={token}")
        };
        let mut out = String::with_capacity(playlist.len() * 2);
        for line in playlist.lines() {
            if !line.starts_with('#') {
                out.push_str(&signed(line));
            } else if let Some((before, rest)) = line.split_once("URI=\"")
                && let Some((uri, after)) = rest.split_once('"')
            {
                out.push_str(&format!("{before}URI=\"{}\"{after}", signed(uri)));
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
        out
    }
}

/// The master playlist: one variant, whose `CODECS` and `BANDWIDTH` are read
/// from the init segment being served.
fn master_playlist(init: &[u8]) -> String {
    let (codec, bandwidth) = match falcon_media::codec_info_from_init(init) {
        Some(info) => (info.codec.clone(), info.bandwidth()),
        // The HEVC fallback is used only when the stream is KNOWN to be
        // H.265 (the init's sample entry is hvc1) and the hvcC is
        // unparsable; anything else falls back to H.264 (stream/hls.md D7).
        None if falcon_media::init_video_codec(init) == Some(falcon_media::VideoCodec::H265) => {
            (HEVC_FALLBACK_CODEC.to_string(), FALLBACK_BANDWIDTH)
        }
        None => (FALLBACK_CODEC.to_string(), FALLBACK_BANDWIDTH),
    };
    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:6\n\
         #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"{codec}\"\n\
         playlist.m3u8\n"
    )
}

async fn live_master(
    State(registry): State<HlsRegistry>,
    Path((camera_id, stream)): Path<(CameraId, String)>,
    Query(token): Query<Token>,
) -> Result<Response, StatusCode> {
    let live = registry.live(camera_id, &stream)?;
    Ok(match live.current_init().await {
        Some(init) => media(PLAYLIST, LIVE_CACHING, token.sign(master_playlist(&init))),
        None => not_yet(),
    })
}

/// The blocking-reload directives (RFC 8216bis §6.2.5): hold the playlist
/// until it has media sequence number `_HLS_msn`, or its part `_HLS_part`.
#[derive(Debug, serde::Deserialize)]
struct ReloadQuery {
    #[serde(rename = "_HLS_msn")]
    msn: Option<u64>,
    #[serde(rename = "_HLS_part")]
    part: Option<u64>,
}

async fn live_playlist(
    State(registry): State<HlsRegistry>,
    Path((camera_id, stream)): Path<(CameraId, String)>,
    Query(ReloadQuery { msn, part }): Query<ReloadQuery>,
    Query(token): Query<Token>,
) -> Result<Response, StatusCode> {
    let live = registry.live(camera_id, &stream)?;
    Ok(match live.media_playlist(msn, part).await {
        Reload::Playlist(body) => media(PLAYLIST, LIVE_CACHING, token.sign(body)),
        Reload::Invalid(why) => (StatusCode::BAD_REQUEST, why).into_response(),
        Reload::TimedOut => {
            counter!("falcon_hls_playlist_timeouts_total",
                "camera" => camera_id.to_string(), "stream" => stream)
            .increment(1);
            not_yet()
        }
    })
}

type LiveFile = Path<(CameraId, String, String)>;

fn found(content_type: &'static str, bytes: Option<Bytes>) -> Result<Response, StatusCode> {
    bytes
        .map(|bytes| media(content_type, LIVE_CACHING, bytes))
        .ok_or(StatusCode::NOT_FOUND)
}

async fn live_init(
    State(registry): State<HlsRegistry>,
    Path((camera_id, stream, file)): LiveFile,
) -> Result<Response, StatusCode> {
    let live = registry.live(camera_id, &stream)?;
    let epoch = file.strip_suffix(".mp4").and_then(|id| id.parse().ok());
    found(INIT, epoch.and_then(|id| live.init(id)))
}

async fn live_segment(
    State(registry): State<HlsRegistry>,
    Path((camera_id, stream, file)): LiveFile,
) -> Result<Response, StatusCode> {
    let live = registry.live(camera_id, &stream)?;
    let msn = file.strip_suffix(".m4s").and_then(|n| n.parse().ok());
    found(SEGMENT, msn.and_then(|msn| live.segment(msn)))
}

async fn live_part(
    State(registry): State<HlsRegistry>,
    Path((camera_id, stream, file)): LiveFile,
) -> Result<Response, StatusCode> {
    let live = registry.live(camera_id, &stream)?;
    let (msn, index) = file
        .strip_suffix(".m4s")
        .and_then(|stem| stem.split_once('.'))
        .and_then(|(msn, index)| Some((msn.parse().ok()?, index.parse().ok()?)))
        .ok_or(StatusCode::NOT_FOUND)?;
    found(SEGMENT, live.part(msn, index).await)
}

/// Query for `vod.m3u8`. Both parameters are required RFC 3339 instants with
/// an explicit offset, bounding the half-open `[start, end)` range the
/// playlist covers (stream/hls.md "Time-range VOD playlists").
#[derive(Debug, serde::Deserialize)]
struct VodQuery {
    start: String,
    end: String,
}

async fn vod_handler(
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
struct RecordingQuery {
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

async fn init_handler(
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

async fn segment_handler(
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

#[cfg(test)]
mod tests;
