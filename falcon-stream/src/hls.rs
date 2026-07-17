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
//! - `GET /streams/{camera_id}/init.m4s` — fMP4 initialization segment
//! - `GET /streams/{camera_id}/segments/{seq}.m4s` — individual segments
//!
//! Low-latency HLS partial segments are NOT implemented yet (tracked as
//! issue #2 — see stream/hls.md D1); the playlist `EXT-X-VERSION` is 6 and
//! the `EXT-X-TARGETDURATION` reflects the configured segment length.

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::{Path, State};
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
    /// Recording id whose init.m4s is current.
    recording_id_str: Option<String>,
    /// Ordered window of most recent segments (oldest first).
    entries: Vec<WindowEntry>,
}

#[derive(Debug, Clone)]
pub struct WindowEntry {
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
                recording_id_str: None,
                entries: Vec::new(),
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
        let mut recording_id_str = None;
        for seg in recent.into_iter().rev() {
            // The recording_id of the newest segment becomes "current".
            recording_id_str = Some(seg.recording_id.to_string());
            entries.push(WindowEntry {
                sequence: seg.sequence,
                duration_seconds: seg.duration_seconds,
                storage_key: seg.storage_key,
            });
        }
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_hls_window_segments", "camera" => self.camera_id.to_string())
            .set(entries.len() as f64);
        self.state.store(Arc::new(WindowState {
            recording_id_str,
            entries,
        }));
        Ok(())
    }

    /// Push a freshly-written segment into the window.
    pub fn ingest_event(&self, event: &SegmentWrittenEvent) {
        if event.camera_id != self.camera_id {
            return;
        }
        let mut new_entries = self.state.load().entries.clone();
        new_entries.push(WindowEntry {
            sequence: event.sequence,
            duration_seconds: event.duration_seconds,
            storage_key: event.storage_key.clone(),
        });
        // Keep the last `window_size`.
        let len = new_entries.len();
        if len > self.window_size {
            new_entries.drain(0..len - self.window_size);
        }
        // Sort by sequence to be tolerant of out-of-order events.
        new_entries.sort_by_key(|e| e.sequence);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_hls_window_segments", "camera" => self.camera_id.to_string())
            .set(new_entries.len() as f64);
        self.state.store(Arc::new(WindowState {
            recording_id_str: Some(event.recording_id.to_string()),
            entries: new_entries,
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
        out.push_str("#EXT-X-MAP:URI=\"init.m4s\"\n");
        for entry in &snapshot.entries {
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

    /// Resolve the storage key for the current recording's init.m4s.
    ///
    /// Primary path (migration 0004): read `init_storage_key` straight from
    /// the current recording row. The window only needs to know *which*
    /// recording is current — not how the recorder spells its keys. The
    /// `rsplit_once("/seg-")` string surgery on the oldest window entry
    /// survives only as a fallback for legacy pre-0004 rows whose
    /// `init_storage_key` is NULL.
    async fn current_init_key(&self) -> Result<Option<String>, StreamError> {
        let (recording_id_str, oldest_key) = {
            let state = self.state.load();
            (
                state.recording_id_str.clone(),
                state.entries.first().map(|e| e.storage_key.clone()),
            )
        };
        let Some(rid_str) = recording_id_str else {
            return Ok(None);
        };

        // Primary: the recording row carries the init key (migration 0004).
        if let Ok(rid) = rid_str.parse::<RecordingId>() {
            if let Some(rec) = self.recordings_repo.get(rid).await? {
                if let Some(key) = rec.init_storage_key {
                    return Ok(Some(key));
                }
            }
        }

        // Fallback for legacy rows: derive from the oldest window entry's key.
        Ok(oldest_key.map(|key| {
            // Storage key prefix: cameras/<camera_id>/segments/recording-<rid>/seg-...
            // The recorder writes init.m4s under .../recording-<rid>/init.m4s.
            let prefix = key
                .rsplit_once("/seg-")
                .map(|(p, _)| p.to_string())
                .unwrap_or_else(|| {
                    format!("cameras/{}/segments/recording-{rid_str}", self.camera_id)
                });
            format!("{prefix}/init.m4s")
        }))
    }

    pub async fn init_bytes(&self) -> Result<Option<Bytes>, StreamError> {
        let Some(key_str) = self.current_init_key().await? else {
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

#[instrument(skip(registry))]
async fn init_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
) -> Result<Response, StatusCode> {
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    match assembler.init_bytes().await {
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
}
