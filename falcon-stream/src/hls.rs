//! HLS (HTTP Live Streaming) assembler + HTTP handlers.
//!
//! For each camera, an [`HlsAssembler`] maintains a rolling window of the
//! most recent segments in memory. The window is bootstrapped from the
//! database at startup and updated incrementally on each new
//! `SegmentWritten` event off the event bus.
//!
//! HTTP routes:
//! - `GET /streams/{camera_id}/master.m3u8` — master playlist
//! - `GET /streams/{camera_id}/playlist.m3u8` — media playlist (live window)
//! - `GET /streams/{camera_id}/init.m4s[?rec=<recording_id>]` — fMP4
//!   initialization segment (current recording, or the given one)
//! - `GET /streams/{camera_id}/segments/{seq}.m4s` — individual segments
//!
//! Low-latency HLS partial segments are NOT implemented yet (tracked as
//! issue #2 — see stream/hls.md D1); the playlist `EXT-X-VERSION` is 6 and
//! the `EXT-X-TARGETDURATION` reflects the configured segment length.

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use dashmap::DashMap;
use falcon_core::{CameraId, RecordingId, SegmentWrittenEvent};
use falcon_db::{RecordingRepo, SegmentRepo};
use falcon_storage::{Storage, StorageKey};
use tracing::{debug, error, instrument, warn};

use crate::error::StreamError;

/// Codec advertised in the master playlist when no init segment is available
/// yet or it cannot be parsed. H.264 baseline, level 3.1 — the safe common
/// denominator most players accept.
const FALLBACK_CODEC: &str = "avc1.42001f";
/// Bandwidth advertised alongside [`FALLBACK_CODEC`] when the real resolution
/// is unknown.
const FALLBACK_BANDWIDTH: u64 = 2_000_000;

/// Per-camera HLS state. Cheap to clone (`Arc`-wrapped internals).
#[derive(Clone)]
pub struct HlsAssembler {
    camera_id: CameraId,
    target_duration_seconds: u32,
    window_size: usize,
    storage: Arc<dyn Storage>,
    segments_repo: Arc<dyn SegmentRepo>,
    recordings_repo: Arc<dyn RecordingRepo>,
    state: Arc<ArcSwap<WindowState>>,
}

#[derive(Debug, Clone)]
struct WindowState {
    /// Recording whose plain `init.m4s` (no `?rec=`) is current — the newest
    /// recording ingested. Older recordings still in the window are addressed
    /// by `init.m4s?rec=<id>`.
    current_recording_id: Option<RecordingId>,
    /// Ordered window of most recent segments (oldest first, grouped by
    /// recording since recording ids are UUIDv7 / time-sortable).
    entries: Vec<WindowEntry>,
    /// RFC 8216 `EXT-X-DISCONTINUITY-SEQUENCE`: the number of recording-switch
    /// discontinuities that have slid out of the front of the live window.
    /// Reset to 0 on bootstrap; incremented in `ingest_event` when a switch
    /// boundary is truncated away.
    discontinuity_sequence: u64,
}

#[derive(Debug, Clone)]
pub struct WindowEntry {
    /// Recording this segment belongs to. Segment sequences restart at 0 per
    /// recording, so a switch between consecutive entries is detected by a
    /// change in this id (drives `EXT-X-DISCONTINUITY` + per-recording MAP).
    pub recording_id: RecordingId,
    pub sequence: u64,
    pub duration_seconds: f64,
    pub storage_key: String,
}

impl std::fmt::Debug for HlsAssembler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsAssembler")
            .field("camera_id", &self.camera_id)
            .field("target_duration_seconds", &self.target_duration_seconds)
            .field("window_size", &self.window_size)
            .finish()
    }
}

impl HlsAssembler {
    #[must_use]
    pub fn new(
        camera_id: CameraId,
        storage: Arc<dyn Storage>,
        segments_repo: Arc<dyn SegmentRepo>,
        recordings_repo: Arc<dyn RecordingRepo>,
        target_duration_seconds: u32,
        window_size: usize,
    ) -> Self {
        Self {
            camera_id,
            target_duration_seconds,
            window_size,
            storage,
            segments_repo,
            recordings_repo,
            state: Arc::new(ArcSwap::from_pointee(WindowState {
                current_recording_id: None,
                entries: Vec::new(),
                discontinuity_sequence: 0,
            })),
        }
    }

    pub fn camera_id(&self) -> CameraId {
        self.camera_id
    }

    /// Load the most recent `window_size` segments for this camera into the
    /// in-memory window. Idempotent; safe to call again on reload.
    #[instrument(skip(self), fields(camera_id = %self.camera_id))]
    pub async fn bootstrap(&self) -> Result<(), StreamError> {
        let recent = self
            .segments_repo
            .list_recent_for_camera(
                self.camera_id,
                u32::try_from(self.window_size).unwrap_or(u32::MAX),
            )
            .await?;
        let mut entries = Vec::with_capacity(recent.len());
        let mut current_recording_id = None;
        for seg in recent.into_iter().rev() {
            // The recording_id of the newest segment becomes "current".
            current_recording_id = Some(seg.recording_id);
            entries.push(WindowEntry {
                recording_id: seg.recording_id,
                sequence: seg.sequence,
                duration_seconds: seg.duration_seconds,
                storage_key: seg.storage_key,
            });
        }
        // Group by recording (UUIDv7 → time-sortable), then by sequence within
        // a recording; the DB already returns this order, but sorting makes the
        // per-recording grouping the playlist relies on explicit.
        entries.sort_by_key(|e| (e.recording_id, e.sequence));
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_hls_window_segments", "camera" => self.camera_id.to_string())
            .set(entries.len() as f64);
        // Bootstrap starts the discontinuity sequence at 0: any recording
        // boundaries currently in the window have not yet slid out.
        self.state.store(Arc::new(WindowState {
            current_recording_id,
            entries,
            discontinuity_sequence: 0,
        }));
        Ok(())
    }

    /// Push a freshly-written segment into the window.
    pub fn ingest_event(&self, event: &SegmentWrittenEvent) {
        if event.camera_id != self.camera_id {
            return;
        }
        let old = self.state.load();
        let mut discontinuity_sequence = old.discontinuity_sequence;
        let mut new_entries = old.entries.clone();
        new_entries.push(WindowEntry {
            recording_id: event.recording_id,
            sequence: event.sequence,
            duration_seconds: event.duration_seconds,
            storage_key: event.storage_key.clone(),
        });
        // Sort by (recording, sequence): recording ids are UUIDv7 so this is
        // chronological, and sequences restart at 0 per recording, so sorting
        // by sequence alone would interleave recordings. This also tolerates
        // out-of-order event delivery.
        new_entries.sort_by_key(|e| (e.recording_id, e.sequence));
        // Keep the last `window_size`. Every recording-switch boundary that
        // slides out of the front bumps EXT-X-DISCONTINUITY-SEQUENCE (RFC 8216).
        let len = new_entries.len();
        if len > self.window_size {
            let drop_count = len - self.window_size;
            for pair in new_entries.windows(2).take(drop_count) {
                if let [dropped, next] = pair {
                    if dropped.recording_id != next.recording_id {
                        discontinuity_sequence += 1;
                    }
                }
            }
            new_entries.drain(0..drop_count);
        }
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_hls_window_segments", "camera" => self.camera_id.to_string())
            .set(new_entries.len() as f64);
        self.state.store(Arc::new(WindowState {
            current_recording_id: Some(event.recording_id),
            entries: new_entries,
            discontinuity_sequence,
        }));
    }

    /// Current window snapshot. Cheap.
    #[must_use]
    pub fn snapshot(&self) -> Vec<WindowEntry> {
        self.state.load().entries.clone()
    }

    /// Render the master playlist: a single variant whose `CODECS` and
    /// `BANDWIDTH` are derived from the camera's actual stream rather than
    /// hardcoded (stream/hls.md Design). The codec string and resolution come
    /// from the fMP4 init segment the recorder produced (its `avcC` carries
    /// the SPS profile/compat/level; the `avc1` sample entry carries the
    /// resolution), so the master playlist stays a pure consumer of what is
    /// actually being served. If no init segment is available yet, or it is
    /// not parseable (e.g. a legacy non-fMP4 recording), a conservative
    /// fallback variant is advertised.
    pub async fn master_playlist(&self) -> String {
        let (codec, bandwidth) = match self.init_bytes().await {
            Ok(Some(init)) => match crate::muxer::codec_info_from_init(&init) {
                Some(info) => (info.codec.clone(), info.bandwidth()),
                None => (FALLBACK_CODEC.to_string(), FALLBACK_BANDWIDTH),
            },
            _ => (FALLBACK_CODEC.to_string(), FALLBACK_BANDWIDTH),
        };
        format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"{codec}\"\n\
             playlist.m3u8\n"
        )
    }

    /// Render the media playlist for the current window.
    pub fn media_playlist(&self) -> String {
        let snapshot = self.state.load();
        let mut out = String::with_capacity(512);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:6\n");
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            self.target_duration_seconds.max(1)
        ));
        out.push_str(&format!(
            "#EXT-X-MEDIA-SEQUENCE:{}\n",
            snapshot.entries.first().map(|e| e.sequence).unwrap_or(0)
        ));
        out.push_str(&format!(
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            snapshot.discontinuity_sequence
        ));
        // Empty window: keep the single plain MAP the pre-discontinuity format
        // emitted, so the byte-for-byte contract holds when there is nothing to
        // group.
        if snapshot.entries.is_empty() {
            out.push_str("#EXT-X-MAP:URI=\"init.m4s\"\n");
        }
        // Per RFC 8216: emit an EXT-X-MAP before the first segment, and an
        // EXT-X-DISCONTINUITY + fresh EXT-X-MAP at every recording switch. The
        // MAP for the current (newest) recording is the plain `init.m4s`; older
        // recordings still in the window are addressed by `init.m4s?rec=<id>`.
        let mut prev_recording: Option<RecordingId> = None;
        for entry in &snapshot.entries {
            if prev_recording != Some(entry.recording_id) {
                if prev_recording.is_some() {
                    out.push_str("#EXT-X-DISCONTINUITY\n");
                }
                if snapshot.current_recording_id == Some(entry.recording_id) {
                    out.push_str("#EXT-X-MAP:URI=\"init.m4s\"\n");
                } else {
                    out.push_str(&format!(
                        "#EXT-X-MAP:URI=\"init.m4s?rec={}\"\n",
                        entry.recording_id
                    ));
                }
                prev_recording = Some(entry.recording_id);
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", entry.duration_seconds));
            out.push_str(&format!("segments/{}.m4s\n", entry.sequence));
        }
        out
    }

    /// Fetch the bytes for the segment with the given sequence from storage.
    pub async fn segment_bytes(&self, sequence: u64) -> Result<Option<Bytes>, StreamError> {
        let storage_key = {
            let snapshot = self.state.load();
            snapshot
                .entries
                .iter()
                .find(|e| e.sequence == sequence)
                .map(|e| e.storage_key.clone())
        };
        // If the segment isn't in the live window, fall back to a DB lookup
        // by camera_id + sequence (this lets viewers seek a few seconds
        // behind without us holding everything in memory).
        let key_str = match storage_key {
            Some(k) => k,
            None => match self.find_in_db(sequence).await? {
                Some(k) => k,
                None => return Ok(None),
            },
        };
        let key = StorageKey::new(key_str.clone()).map_err(StreamError::Storage)?;
        match self.storage.get(&key).await {
            Ok(b) => Ok(Some(b)),
            Err(falcon_storage::StorageError::NotFound { .. }) => Ok(None),
            Err(e) => Err(StreamError::Storage(e)),
        }
    }

    async fn find_in_db(&self, sequence: u64) -> Result<Option<String>, StreamError> {
        let recent = self
            .segments_repo
            .list_recent_for_camera(self.camera_id, 1024)
            .await?;
        Ok(recent
            .into_iter()
            .find(|s| s.sequence == sequence)
            .map(|s| s.storage_key))
    }

    /// Resolve the storage key for a specific recording's init.m4s.
    ///
    /// Primary path (migration 0004): read `init_storage_key` straight from the
    /// recording row (`RecordingRepo::get`). The window only needs to know
    /// *which* recording — not how the recorder spells its keys. An unknown
    /// recording id yields `Ok(None)` (→ 404). The `rsplit_once("/seg-")`
    /// string surgery survives only as a fallback for legacy pre-0004 rows
    /// whose `init_storage_key` is NULL, deriving the prefix from a window
    /// entry that belongs to the same recording.
    async fn init_key_for(&self, rid: RecordingId) -> Result<Option<String>, StreamError> {
        match self.recordings_repo.get(rid).await? {
            Some(rec) => {
                if let Some(key) = rec.init_storage_key {
                    return Ok(Some(key));
                }
                // Legacy NULL init key: fall through to key surgery.
            }
            // Unknown recording: no init to serve.
            None => return Ok(None),
        }

        // Fallback for legacy rows: derive from a window entry of this
        // recording (the oldest entry when the id is the current recording).
        let entry_key = {
            let state = self.state.load();
            state
                .entries
                .iter()
                .find(|e| e.recording_id == rid)
                .or_else(|| state.entries.first())
                .map(|e| e.storage_key.clone())
        };
        // Storage key prefix: cameras/<camera_id>/segments/recording-<rid>/seg-...
        // The recorder writes init.m4s under .../recording-<rid>/init.m4s.
        let prefix = entry_key
            .as_deref()
            .and_then(|key| key.rsplit_once("/seg-"))
            .map(|(p, _)| p.to_string())
            .unwrap_or_else(|| format!("cameras/{}/segments/recording-{rid}", self.camera_id));
        Ok(Some(format!("{prefix}/init.m4s")))
    }

    /// Init bytes for the current (newest) recording — served for the plain
    /// `init.m4s` URI with no `?rec=` param.
    pub async fn init_bytes(&self) -> Result<Option<Bytes>, StreamError> {
        let Some(rid) = self.state.load().current_recording_id else {
            return Ok(None);
        };
        self.init_bytes_for(rid).await
    }

    /// Init bytes for a specific recording — served for `init.m4s?rec=<id>`, the
    /// per-recording MAP the media playlist emits after a recording switch.
    pub async fn init_bytes_for(&self, rid: RecordingId) -> Result<Option<Bytes>, StreamError> {
        let Some(key_str) = self.init_key_for(rid).await? else {
            return Ok(None);
        };
        let key = StorageKey::new(key_str).map_err(StreamError::Storage)?;
        match self.storage.get(&key).await {
            Ok(b) => Ok(Some(b)),
            Err(falcon_storage::StorageError::NotFound { .. }) => Ok(None),
            Err(e) => Err(StreamError::Storage(e)),
        }
    }
}

/// Registry of HLS assemblers, keyed by camera id. Used as axum state.
#[derive(Clone, Default)]
pub struct HlsRegistry {
    inner: Arc<DashMap<CameraId, Arc<HlsAssembler>>>,
}

impl std::fmt::Debug for HlsRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsRegistry")
            .field("cameras", &self.inner.len())
            .finish()
    }
}

impl HlsRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
        }
    }

    pub fn register(&self, assembler: Arc<HlsAssembler>) {
        self.inner.insert(assembler.camera_id, assembler);
    }

    /// Remove a camera's assembler (runtime camera removal,
    /// server/wiring.md runtime lifecycle). Subsequent `/streams/{id}/*`
    /// requests 404; returns the assembler if one was registered.
    pub fn deregister(&self, camera_id: CameraId) -> Option<Arc<HlsAssembler>> {
        self.inner
            .remove(&camera_id)
            .map(|(_, assembler)| assembler)
    }

    pub fn get(&self, camera_id: CameraId) -> Option<Arc<HlsAssembler>> {
        self.inner.get(&camera_id).map(|r| r.clone())
    }

    pub fn cameras(&self) -> Vec<CameraId> {
        self.inner.iter().map(|e| *e.key()).collect()
    }

    /// Build an axum router with all HLS routes mounted under `/streams`.
    /// Note: axum 0.8 disallows a literal suffix after a path parameter, so
    /// the segment route is `/segments/{filename}` and the handler parses the
    /// "{sequence}.m4s" form.
    pub fn router(self) -> Router {
        Router::new()
            .route("/streams/{camera_id}/master.m3u8", get(master_handler))
            .route("/streams/{camera_id}/playlist.m3u8", get(playlist_handler))
            .route("/streams/{camera_id}/init.m4s", get(init_handler))
            .route(
                "/streams/{camera_id}/segments/{filename}",
                get(segment_handler),
            )
            .with_state(self)
    }
}

#[instrument(skip(registry))]
async fn master_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
) -> Result<Response, StatusCode> {
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    let body = assembler.master_playlist().await;
    debug!(%camera_id, "serving master.m3u8");
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response())
}

#[instrument(skip(registry))]
async fn playlist_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
) -> Result<Response, StatusCode> {
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    let body = assembler.media_playlist();
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response())
}

/// Query for `GET /streams/{camera_id}/init.m4s`. `rec` selects a specific
/// recording's init segment (used by the per-recording `EXT-X-MAP` the media
/// playlist emits after a switch); absent, the current recording is served, so
/// bare `init.m4s` URIs in HA configs and players keep working.
#[derive(Debug, Default, serde::Deserialize)]
struct InitQuery {
    rec: Option<String>,
}

#[instrument(skip(registry))]
async fn init_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
    Query(query): Query<InitQuery>,
) -> Result<Response, StatusCode> {
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    let bytes = match query.rec {
        // An unparseable id is not a known recording → 404.
        Some(rec) => {
            let rid = rec
                .parse::<RecordingId>()
                .map_err(|_| StatusCode::NOT_FOUND)?;
            assembler.init_bytes_for(rid).await
        }
        None => assembler.init_bytes().await,
    };
    match bytes {
        Ok(Some(bytes)) => Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "video/mp4"),
                (header::CACHE_CONTROL, "max-age=86400"),
            ],
            bytes,
        )
            .into_response()),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            error!(%e, "init segment fetch failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[instrument(skip(registry))]
async fn segment_handler(
    State(registry): State<HlsRegistry>,
    Path((camera_id, filename)): Path<(CameraId, String)>,
) -> Result<Response, StatusCode> {
    // Expected shape: "<sequence>.m4s".
    let sequence: u64 = filename
        .strip_suffix(".m4s")
        .and_then(|s| s.parse().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    match assembler.segment_bytes(sequence).await {
        Ok(Some(bytes)) => Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "video/iso.segment"),
                (header::CACHE_CONTROL, "max-age=3600"),
            ],
            bytes,
        )
            .into_response()),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            warn!(%camera_id, %sequence, error = %e, "segment fetch failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use bytes::Bytes;
    use chrono::Utc;
    use falcon_core::{CameraId, RecordingId, SegmentId};
    use falcon_db::{
        Pool, Recording, RecordingRepo, Segment, SqlxCameraRepo, SqlxRecordingRepo, SqlxSegmentRepo,
    };
    use falcon_storage::{ContentType, OpendalStorage, Storage, StorageKey};
    use tower::ServiceExt as _;

    use super::*;
    use crate::test_helpers::insert_camera;

    fn make_segment(
        camera_id: CameraId,
        recording_id: RecordingId,
        sequence: u64,
        storage_key: String,
    ) -> Segment {
        Segment {
            id: SegmentId::new(),
            recording_id,
            camera_id,
            sequence,
            started_at: Utc::now(),
            duration_seconds: 2.0,
            size_bytes: 10,
            storage_key,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        }
    }

    async fn setup() -> (CameraId, Arc<HlsAssembler>, Arc<dyn Storage>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let rec: Recording = recordings.start(camera_id, Utc::now()).await.unwrap();

        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Pre-populate 3 segments in storage + db.
        for seq in 0..3u64 {
            let key_str = format!(
                "cameras/{camera_id}/segments/recording-{}/seg-{seq:08}.m4s",
                rec.id
            );
            let payload = Bytes::from(format!("seg-{seq}").into_bytes());
            storage
                .put(
                    &StorageKey::new(key_str.clone()).unwrap(),
                    payload,
                    ContentType::new("video/iso.segment"),
                )
                .await
                .unwrap();
            let seg = make_segment(camera_id, rec.id, seq, key_str);
            segments.insert(&seg).await.unwrap();
        }
        // Also write the init segment and record its key on the recording
        // row (migration 0004), so init resolution reads it from the row.
        let init_key = format!("cameras/{camera_id}/segments/recording-{}/init.m4s", rec.id);
        storage
            .put(
                &StorageKey::new(init_key.clone()).unwrap(),
                Bytes::from_static(b"init-bytes"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings.set_init_key(rec.id, &init_key).await.unwrap();

        let assembler = Arc::new(HlsAssembler::new(
            camera_id,
            storage.clone(),
            segments,
            recordings,
            2,
            4,
        ));
        assembler.bootstrap().await.unwrap();
        (camera_id, assembler, storage)
    }

    #[tokio::test]
    async fn bootstrap_loads_recent_segments() {
        let (_, assembler, _) = setup().await;
        let snap = assembler.snapshot();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].sequence, 0);
        assert_eq!(snap[2].sequence, 2);
    }

    #[tokio::test]
    async fn media_playlist_contains_all_entries() {
        let (_, assembler, _) = setup().await;
        let playlist = assembler.media_playlist();
        assert!(playlist.contains("#EXTM3U"));
        assert!(playlist.contains("#EXT-X-VERSION:6"));
        assert!(playlist.contains("#EXT-X-MAP:URI=\"init.m4s\""));
        assert!(playlist.contains("segments/0.m4s"));
        assert!(playlist.contains("segments/1.m4s"));
        assert!(playlist.contains("segments/2.m4s"));
    }

    #[tokio::test]
    async fn ingest_event_appends_and_truncates_window() {
        let (camera_id, assembler, _) = setup().await;
        // Simulate a new segment via event ingestion.
        let recording_id = RecordingId::new();
        let storage_key =
            format!("cameras/{camera_id}/segments/recording-{recording_id}/seg-00000004.m4s",);
        assembler.ingest_event(&SegmentWrittenEvent {
            camera_id,
            recording_id,
            segment_id: SegmentId::new(),
            sequence: 4,
            duration_seconds: 2.0,
            size_bytes: 1,
            storage_key,
        });
        let snap = assembler.snapshot();
        assert!(snap.last().unwrap().sequence == 4);
        // 3 original + 1 new = 4 (window size limit), ok
        assert_eq!(snap.len(), 4);
    }

    #[tokio::test]
    async fn segment_handler_returns_bytes() {
        let (camera_id, assembler, _) = setup().await;
        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/segments/1.m4s"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"seg-1");
    }

    /// S70: a removed camera's assembler deregisters, so its `/streams/*`
    /// surface 404s instead of serving a stale window (server/wiring.md
    /// runtime lifecycle).
    #[tokio::test]
    async fn deregister_removes_camera_from_registry_and_routes() {
        let (camera_id, assembler, _) = setup().await;
        let registry = HlsRegistry::new();
        registry.register(assembler);
        assert!(registry.get(camera_id).is_some());

        let removed = registry.deregister(camera_id);
        assert!(removed.is_some(), "deregister returns the assembler");
        assert!(registry.get(camera_id).is_none());
        assert!(registry.deregister(camera_id).is_none(), "idempotent");

        let app = registry.router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/playlist.m3u8"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn init_handler_returns_init_segment() {
        let (camera_id, assembler, _) = setup().await;
        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/init.m4s"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"init-bytes");
    }

    #[tokio::test]
    async fn init_resolves_from_recording_row_not_key_surgery() {
        // The recording row's init_storage_key points at a location the
        // "/seg-" derivation would never produce; init must serve THOSE bytes,
        // proving the key comes from the row (migration 0004), not surgery.
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let rec = recordings.start(camera_id, Utc::now()).await.unwrap();
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // One media segment whose key follows the usual layout.
        let seg_key = format!(
            "cameras/{camera_id}/segments/recording-{}/seg-00000000.m4s",
            rec.id
        );
        storage
            .put(
                &StorageKey::new(seg_key.clone()).unwrap(),
                Bytes::from_static(b"seg-0"),
                ContentType::new("video/iso.segment"),
            )
            .await
            .unwrap();
        segments
            .insert(&make_segment(camera_id, rec.id, 0, seg_key))
            .await
            .unwrap();

        // Init lives at a DISTINCT, non-derivable key recorded on the row.
        let row_init_key = format!("cameras/{camera_id}/inits/{}.m4s", rec.id);
        storage
            .put(
                &StorageKey::new(row_init_key.clone()).unwrap(),
                Bytes::from_static(b"row-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings
            .set_init_key(rec.id, &row_init_key)
            .await
            .unwrap();

        let assembler = HlsAssembler::new(camera_id, storage, segments, recordings, 2, 4);
        assembler.bootstrap().await.unwrap();
        let bytes = assembler.init_bytes().await.unwrap().unwrap();
        assert_eq!(&bytes[..], b"row-init");
    }

    #[tokio::test]
    async fn init_falls_back_to_key_surgery_for_legacy_null_row() {
        // A pre-0004 recording has init_storage_key = NULL; the assembler must
        // still resolve init.m4s by deriving it from the oldest window entry.
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        // start() leaves init_storage_key NULL — the legacy shape.
        let rec = recordings.start(camera_id, Utc::now()).await.unwrap();
        assert_eq!(rec.init_storage_key, None);
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        let seg_key = format!(
            "cameras/{camera_id}/segments/recording-{}/seg-00000000.m4s",
            rec.id
        );
        storage
            .put(
                &StorageKey::new(seg_key.clone()).unwrap(),
                Bytes::from_static(b"seg-0"),
                ContentType::new("video/iso.segment"),
            )
            .await
            .unwrap();
        segments
            .insert(&make_segment(camera_id, rec.id, 0, seg_key))
            .await
            .unwrap();
        // Init at the derived location .../recording-<rid>/init.m4s.
        let derived_init = format!("cameras/{camera_id}/segments/recording-{}/init.m4s", rec.id);
        storage
            .put(
                &StorageKey::new(derived_init).unwrap(),
                Bytes::from_static(b"legacy-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();

        let assembler = HlsAssembler::new(camera_id, storage, segments, recordings, 2, 4);
        assembler.bootstrap().await.unwrap();
        let bytes = assembler.init_bytes().await.unwrap().unwrap();
        assert_eq!(&bytes[..], b"legacy-init");
    }

    #[tokio::test]
    async fn unknown_camera_returns_404() {
        let registry = HlsRegistry::new();
        let app = registry.router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{}/playlist.m3u8", CameraId::new()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn segment_not_in_window_falls_back_to_db_lookup() {
        let (_camera_id, assembler, _) = setup().await;
        // Bootstrap loaded all 3 segments, so 0 is in the window. Verify
        // by lookup: bytes match the recorded payload.
        let bytes = assembler.segment_bytes(0).await.unwrap().unwrap();
        assert_eq!(&bytes[..], b"seg-0");
        // Sequence beyond what's recorded -> None.
        assert!(assembler.segment_bytes(99).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn handlers_set_correct_content_type() {
        let (camera_id, assembler, _) = setup().await;
        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/playlist.m3u8"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/vnd.apple.mpegurl"
        );
        // Avoid an unused import warning under cfg(test).
        let _ = Duration::from_secs(1);
    }

    // ---- Recording-switch (EXT-X-DISCONTINUITY) tests ----

    /// Assembler with no window contents, backed by real (empty) repos +
    /// storage. Playlist rendering is pure in-memory, so window contents are
    /// driven by `ingest_event` with explicit recording ids below.
    async fn bare_assembler(window_size: usize) -> (CameraId, Arc<HlsAssembler>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let assembler = Arc::new(HlsAssembler::new(
            camera_id,
            storage,
            segments,
            recordings,
            2,
            window_size,
        ));
        (camera_id, assembler)
    }

    fn ingest_seg(asm: &HlsAssembler, camera_id: CameraId, rid: RecordingId, sequence: u64) {
        asm.ingest_event(&SegmentWrittenEvent {
            camera_id,
            recording_id: rid,
            segment_id: SegmentId::new(),
            sequence,
            duration_seconds: 2.0,
            size_bytes: 1,
            storage_key: format!(
                "cameras/{camera_id}/segments/recording-{rid}/seg-{sequence:08}.m4s"
            ),
        });
    }

    #[tokio::test]
    async fn media_playlist_marks_recording_switch() {
        let (camera_id, asm) = bare_assembler(12).await;
        // Explicit, ordered ids so rec_b sorts after rec_a (UUIDv7 semantics).
        let rec_a = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let rec_b = RecordingId::from_uuid(uuid::Uuid::from_u128(2));
        ingest_seg(&asm, camera_id, rec_a, 0);
        ingest_seg(&asm, camera_id, rec_a, 1);
        ingest_seg(&asm, camera_id, rec_b, 0);
        ingest_seg(&asm, camera_id, rec_b, 1);

        let pl = asm.media_playlist();

        // No switch has slid out of the window yet.
        assert!(pl.contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n"));
        // Exactly one discontinuity, at the A→B boundary. (The SEQUENCE tag
        // does not match this because it is followed by `-`, not a newline.)
        assert_eq!(pl.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
        // Older recording A is addressed by its explicit init URI, before its
        // first segment.
        assert!(pl.contains(&format!(
            "#EXT-X-MAP:URI=\"init.m4s?rec={rec_a}\"\n#EXTINF:2.000,\nsegments/0.m4s\n"
        )));
        // The switch: discontinuity, then the CURRENT recording's plain MAP,
        // then B's first segment — exact tag ordering.
        assert!(pl.contains(
            "segments/1.m4s\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"init.m4s\"\n\
             #EXTINF:2.000,\n\
             segments/0.m4s\n"
        ));
    }

    #[tokio::test]
    async fn discontinuity_sequence_increments_only_when_boundary_leaves_window() {
        let (camera_id, asm) = bare_assembler(4).await;
        let rec_a = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let rec_b = RecordingId::from_uuid(uuid::Uuid::from_u128(2));
        // Fill the window across the switch: [A0, A1, B0, B1].
        ingest_seg(&asm, camera_id, rec_a, 0);
        ingest_seg(&asm, camera_id, rec_a, 1);
        ingest_seg(&asm, camera_id, rec_b, 0);
        ingest_seg(&asm, camera_id, rec_b, 1);
        // Boundary still in the window → sequence stays 0.
        assert!(
            asm.media_playlist()
                .contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n")
        );

        // Drop A0 (A0→A1, same recording): still 0.
        ingest_seg(&asm, camera_id, rec_b, 2);
        assert!(
            asm.media_playlist()
                .contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n")
        );

        // Drop A1 (A1→B0, the switch boundary): now 1, and no tag remains
        // because the window holds a single recording again.
        ingest_seg(&asm, camera_id, rec_b, 3);
        let pl = asm.media_playlist();
        assert!(pl.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"));
        assert_eq!(pl.matches("#EXT-X-DISCONTINUITY\n").count(), 0);
    }

    #[tokio::test]
    async fn single_recording_playlist_only_adds_discontinuity_sequence_zero() {
        // setup(): one recording, segments 0..3, target_duration 2, current.
        let (_, assembler, _) = setup().await;
        let pl = assembler.media_playlist();
        // Byte-for-byte the pre-discontinuity format plus the new
        // DISCONTINUITY-SEQUENCE:0 line, and a plain (current) MAP.
        let expected = "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-TARGETDURATION:2\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
             #EXT-X-MAP:URI=\"init.m4s\"\n\
             #EXTINF:2.000,\nsegments/0.m4s\n\
             #EXTINF:2.000,\nsegments/1.m4s\n\
             #EXTINF:2.000,\nsegments/2.m4s\n";
        assert_eq!(pl, expected);
    }

    #[tokio::test]
    async fn init_handler_serves_by_rec_param_current_and_404s_unknown() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Current recording: one segment in the window + its own init.
        let rec_cur = recordings.start(camera_id, Utc::now()).await.unwrap();
        let cur_seg_key = format!(
            "cameras/{camera_id}/segments/recording-{}/seg-00000000.m4s",
            rec_cur.id
        );
        storage
            .put(
                &StorageKey::new(cur_seg_key.clone()).unwrap(),
                Bytes::from_static(b"cur-seg"),
                ContentType::new("video/iso.segment"),
            )
            .await
            .unwrap();
        segments
            .insert(&make_segment(camera_id, rec_cur.id, 0, cur_seg_key))
            .await
            .unwrap();
        let cur_init = format!("cameras/{camera_id}/inits/{}.m4s", rec_cur.id);
        storage
            .put(
                &StorageKey::new(cur_init.clone()).unwrap(),
                Bytes::from_static(b"cur-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings
            .set_init_key(rec_cur.id, &cur_init)
            .await
            .unwrap();

        // An older recording addressable only by row (not in the window).
        let rec_old = recordings.start(camera_id, Utc::now()).await.unwrap();
        let old_init = format!("cameras/{camera_id}/inits/{}.m4s", rec_old.id);
        storage
            .put(
                &StorageKey::new(old_init.clone()).unwrap(),
                Bytes::from_static(b"old-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings
            .set_init_key(rec_old.id, &old_init)
            .await
            .unwrap();

        let assembler = Arc::new(HlsAssembler::new(
            camera_id, storage, segments, recordings, 2, 4,
        ));
        assembler.bootstrap().await.unwrap();
        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();

        // ?rec=<old> serves that recording's init from its row.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/init.m4s?rec={}", rec_old.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"old-init");

        // No param serves the current recording.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/init.m4s"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"cur-init");

        // Unknown recording id → 404.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/streams/{camera_id}/init.m4s?rec={}",
                        RecordingId::new()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bootstrap_reconstructs_recording_boundary() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Two recordings; the 2ms gap guarantees rec_b's UUIDv7 sorts after
        // rec_a and its segments carry a later started_at (newest = current).
        let rec_a = recordings.start(camera_id, Utc::now()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let rec_b = recordings.start(camera_id, Utc::now()).await.unwrap();
        assert!(rec_b.id > rec_a.id, "rec_b must sort after rec_a");

        let base = Utc::now();
        for (rec_id, seq, offset) in [
            (rec_a.id, 0u64, 0i64),
            (rec_a.id, 1, 1),
            (rec_b.id, 0, 2),
            (rec_b.id, 1, 3),
        ] {
            let key = format!("cameras/{camera_id}/segments/recording-{rec_id}/seg-{seq:08}.m4s");
            let mut seg = make_segment(camera_id, rec_id, seq, key);
            seg.started_at = base + chrono::Duration::seconds(offset);
            segments.insert(&seg).await.unwrap();
        }

        let assembler = HlsAssembler::new(camera_id, storage, segments, recordings, 2, 12);
        assembler.bootstrap().await.unwrap();

        // Window is grouped rec_a then rec_b.
        let snap = assembler.snapshot();
        assert_eq!(snap.len(), 4);
        assert_eq!(snap[0].recording_id, rec_a.id);
        assert_eq!(snap[1].recording_id, rec_a.id);
        assert_eq!(snap[2].recording_id, rec_b.id);
        assert_eq!(snap[3].recording_id, rec_b.id);

        // The boundary is reconstructed: one discontinuity, older recording
        // gets its ?rec= MAP, current (rec_b) keeps the plain one.
        let pl = assembler.media_playlist();
        assert_eq!(pl.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
        assert!(pl.contains(&format!("#EXT-X-MAP:URI=\"init.m4s?rec={}\"\n", rec_a.id)));
        assert!(pl.contains(
            "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.m4s\"\n#EXTINF:2.000,\nsegments/0.m4s\n"
        ));
    }
}
