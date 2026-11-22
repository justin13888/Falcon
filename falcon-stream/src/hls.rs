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
//! - `GET /streams/{camera_id}/segments/{seq}.m4s?rec=<recording_id>` —
//!   individual segments; sequences restart at 0 per recording, so the
//!   `rec` parameter is required and only the exact `(recording, sequence)`
//!   pair resolves (stream/hls.md D8)
//! - `GET /streams/{camera_id}/vod.m3u8?start=<RFC3339>&end=<RFC3339>` —
//!   time-range VOD playlist for historical playback (stream/hls.md D6)
//!
//! - `GET /streams/{camera_id}/parts/{seq}.{index}.m4s?rec=<recording_id>` —
//!   an LL-HLS partial segment, served from memory and never stored
//!
//! Low-latency HLS is per-camera and opt-in (`cameras.*.llhls`,
//! [stream/hls.md] D1). A camera with it off serves the plain playlist
//! unchanged and buffers no parts; one with it on additionally advertises
//! `EXT-X-SERVER-CONTROL`, `EXT-X-PART-INF`, `EXT-X-PART` and
//! `EXT-X-PRELOAD-HINT`, and honours `_HLS_msn`/`_HLS_part` blocking
//! reload.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use dashmap::DashMap;
use falcon_core::{CameraId, RecordingId, SegmentWrittenEvent};
use falcon_db::{RecordingRepo, SegmentRepo, SegmentWindow};
use falcon_storage::{Storage, StorageKey};
use jiff::Timestamp;
use metrics::counter;
use tracing::{debug, error, instrument, warn};

use crate::error::StreamError;

/// How far past its target a segment may run before the recorder force-cuts
/// it without a keyframe (`max_segment_duration / target_segment_duration`
/// for the shipped defaults, [stream/recording.md] "Media segment"). The
/// blocking-reload part bound is sized from it, because a segment that misses
/// its keyframe holds proportionally more parts than TARGETDURATION suggests.
const MAX_SEGMENT_OVERRUN_FACTOR: f64 = 4.0;

/// Ceiling on how long a blocking playlist reload is held. RFC 8216bis
/// advises a server not to hold one much beyond three target durations; past
/// that a stale playlist beats a hung request, and the client reloads. Kept
/// well under any sane reverse-proxy read timeout
/// ([../operations/reverse-proxy.md]).
const BLOCKING_RELOAD_TIMEOUT: Duration = Duration::from_secs(6);

/// How many segments' worth of parts the live buffer keeps. RFC 8216bis
/// requires parts to remain available for at least three target durations
/// past the live edge, which is what a player rewinding to `PART-HOLD-BACK`
/// reaches for.
const PART_RETAIN_SEGMENTS: usize = 3;

/// Codec advertised in the master playlist when no init segment is available
/// yet or it cannot be parsed. H.264 baseline, level 3.1 — the safe common
/// denominator most players accept. An *unknown* codec always falls back
/// here, never to [`HEVC_FALLBACK_CODEC`]: advertising HEVC to a client that
/// cannot decode it is worse than advertising H.264 to one that can
/// (stream/hls.md D7).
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
/// Cap on the VOD generator's segment-row query (stream/hls.md). Six hours at
/// the fastest plausible segment cadence (~0.33 s) still fits; this is a
/// defense against a pathological duration config, not a pagination surface.
const VOD_SEGMENT_LIMIT: u32 = 65_536;

/// Pinned 400 body for an over-long VOD range (stream/hls.md "Maximum span").
fn vod_span_rejection_message() -> String {
    format!("vod range exceeds maximum span of {VOD_MAX_SPAN_SECONDS} seconds")
}

/// One LL-HLS partial segment, published by the recorder as soon as it is
/// muxed ([stream/hls.md] `EXT-X-PART`).
///
/// Parts live in memory only. They are never written to object storage: the
/// finished segment already carries the same bytes, and a surveillance host
/// often runs its metadata plane on flash whose write budget is a design
/// constraint ([operations/host-setup.md] "Write budget"). Publishing a part
/// therefore costs RAM bounded by the part buffer, and nothing else.
#[derive(Debug, Clone)]
pub struct MediaPart {
    /// The recording the part's segment belongs to.
    pub recording_id: RecordingId,
    /// The sequence of the segment this part belongs to.
    pub segment_sequence: u64,
    /// 0-based index within that segment.
    pub index: u32,
    /// The part's own duration.
    pub duration: Duration,
    /// Whether the part begins with a keyframe, i.e. is independently
    /// decodable (`INDEPENDENT=YES`). Only the first part of a
    /// keyframe-aligned segment is.
    pub independent: bool,
    /// The muxed `moof`+`mdat` bytes (the first part of a segment also
    /// carries its `styp`).
    pub bytes: Bytes,
}

/// Where the recorder publishes parts as it muxes them.
///
/// Kept as a trait so the recorder never depends on the assembler: a
/// recording-only deployment, and every recorder unit test, passes nothing
/// and pays nothing.
pub trait LivePartSink: Send + Sync + 'static {
    /// Publish one freshly-muxed part. Must not block: the recorder calls
    /// this on the frame path.
    fn publish_part(&self, part: MediaPart);
}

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
    /// `EXT-X-PART-INF:PART-TARGET`, and the basis for `PART-HOLD-BACK`.
    /// Must match the recorder's `part_duration` for the same camera, or the
    /// playlist advertises a cadence the media does not have.
    part_target: Option<Duration>,
    /// The live edge's parts, oldest first, bounded by
    /// [`PART_RETAIN_SEGMENTS`]. Memory only — parts are never stored
    /// ([../operations/host-setup.md] "Write budget").
    parts: Arc<parking_lot::Mutex<std::collections::VecDeque<MediaPart>>>,
    /// Wakes blocking playlist reloads. Carries the newest published part's
    /// position, which is exactly what `_HLS_msn`/`_HLS_part` name.
    part_signal: Arc<tokio::sync::watch::Sender<PartCursor>>,
}

/// A position in the part stream: the media sequence number of a segment and
/// a part index within it. Ordered, so a blocking reload is a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct PartCursor {
    /// `EXT-X-MEDIA-SEQUENCE`-relative segment number.
    pub media_sequence: u64,
    /// 0-based part index within that segment.
    pub part_index: u32,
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
    /// RFC 8216 `EXT-X-MEDIA-SEQUENCE`: the number of entries evicted from
    /// the front of the live window since this window state was created.
    /// Seeded at 0 on bootstrap and only ever incremented, so the tag never
    /// decreases across reloads (§6.2.2) — per-recording segment sequences
    /// restart at 0 and cannot serve this role (stream/hls.md D8).
    media_sequence_base: u64,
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
                media_sequence_base: 0,
            })),
            part_target: None,
            parts: Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new())),
            part_signal: Arc::new(tokio::sync::watch::Sender::new(PartCursor::default())),
        }
    }

    /// Turn Low-Latency HLS on for this camera and advertise its real part
    /// cadence.
    ///
    /// Must be the recorder's `part_duration` for the same camera:
    /// `PART-TARGET` is a promise to the player about the media it is about
    /// to fetch. Without this the assembler emits a plain HLS version-6
    /// playlist — no `EXT-X-SERVER-CONTROL`, no `EXT-X-PART`, no preload hint
    /// — and blocking reload is refused, which is the default
    /// (`cameras.*.llhls`, [stream/hls.md] D1).
    #[must_use]
    pub fn with_part_target(mut self, part_target: Duration) -> Self {
        self.part_target = Some(part_target);
        self
    }

    /// Whether this camera serves Low-Latency HLS.
    #[must_use]
    pub fn low_latency(&self) -> bool {
        self.part_target.is_some()
    }

    /// The newest published part's position, and a subscription to changes.
    #[must_use]
    pub fn part_cursor(&self) -> tokio::sync::watch::Receiver<PartCursor> {
        self.part_signal.subscribe()
    }

    /// Where a part sits relative to `EXT-X-MEDIA-SEQUENCE`.
    ///
    /// A part whose segment is already in the window is numbered by its
    /// position there; a part of the segment still being recorded belongs to
    /// the next media sequence number, which is the one a blocking reload
    /// asks for at the live edge.
    fn cursor_for(&self, state: &WindowState, part: &MediaPart) -> PartCursor {
        let index = state.entries.iter().position(|e| {
            e.recording_id == part.recording_id && e.sequence == part.segment_sequence
        });
        let media_sequence = match index {
            Some(i) => state.media_sequence_base + i as u64,
            None => state.media_sequence_base + state.entries.len() as u64,
        };
        PartCursor {
            media_sequence,
            part_index: part.index,
        }
    }

    /// Hold until the part at `target` has been published, or until the
    /// blocking-reload cap (6 s) expires.
    ///
    /// `false` means the hold expired without the part arriving. RFC 8216bis
    /// §6.2.5.2 makes that a 503: a 200 carrying a playlist that does not
    /// contain the requested part reads to a client as "this part will never
    /// exist", and it has no way to tell that from a server that simply gave
    /// up waiting. A request for a position already past returns
    /// immediately, which is what makes a client that fell behind catch up
    /// rather than park.
    pub async fn await_part(&self, target: PartCursor) -> bool {
        let mut rx = self.part_signal.subscribe();
        if *rx.borrow_and_update() >= target {
            return true;
        }
        // The inner block reports whether the target was actually reached: it
        // also exits when the sender is dropped, and treating that as success
        // would serve the stale 200 the 503 exists to prevent.
        tokio::time::timeout(BLOCKING_RELOAD_TIMEOUT, async {
            while rx.changed().await.is_ok() {
                if *rx.borrow_and_update() >= target {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    /// The highest part index a segment of this camera could hold, with
    /// generous headroom.
    ///
    /// Derived from the advertised target duration over the part target
    /// rather than pinned, so a camera with a short part target is not
    /// refused positions it will genuinely reach, and doubled so that a
    /// segment running over its target still resolves.
    #[must_use]
    pub fn max_parts_per_segment(&self) -> u32 {
        let Some(part_target) = self.part_target else {
            return 0;
        };
        // From the length a segment may actually reach, not its target: a
        // segment that misses its keyframe runs on to `max_segment_duration`
        // and legitimately holds proportionally more parts. Sizing this off
        // TARGETDURATION refused part indices a camera with a long GOP really
        // reaches, so a player asking for the next part at the live edge got
        // a 400 instead of the blocking wait it asked for.
        let per_segment = (f64::from(self.target_duration_seconds) * MAX_SEGMENT_OVERRUN_FACTOR
            / part_target.as_secs_f64().max(0.001))
        .ceil();
        // Saturating: a pathological target must widen the bound, never wrap it.
        let doubled = (per_segment * 2.0).min(f64::from(u32::MAX));
        (doubled as u32).max(4)
    }

    /// The media sequence number a blocking reload may legitimately ask for
    /// at the furthest: the last segment in the window, plus the segment
    /// currently accumulating, plus the one after it (RFC 8216bis §6.2.5.2
    /// allows last + 2).
    #[must_use]
    pub fn max_blocking_media_sequence(&self) -> u64 {
        let state = self.state.load();
        state
            .media_sequence_base
            .saturating_add(state.entries.len() as u64)
            .saturating_add(1)
    }

    /// Read one buffered part's bytes, if it is still at the live edge.
    #[must_use]
    pub fn part_bytes(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        index: u32,
    ) -> Option<Bytes> {
        self.parts
            .lock()
            .iter()
            .find(|p| {
                p.recording_id == recording_id && p.segment_sequence == sequence && p.index == index
            })
            .map(|p| p.bytes.clone())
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
        // Bootstrap seeds both counters at 0: any recording boundaries
        // currently in the window have not yet slid out, and nothing has been
        // evicted from this (fresh) window state yet.
        self.state.store(Arc::new(WindowState {
            current_recording_id,
            entries,
            discontinuity_sequence: 0,
            media_sequence_base: 0,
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
        let mut media_sequence_base = old.media_sequence_base;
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
        // Every evicted entry bumps EXT-X-MEDIA-SEQUENCE's monotonic base.
        let len = new_entries.len();
        if len > self.window_size {
            let drop_count = len - self.window_size;
            media_sequence_base += drop_count as u64;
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
            media_sequence_base,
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
                // The HEVC fallback is used only when the stream is KNOWN to
                // be H.265 (the init's sample entry is hvc1) and the hvcC is
                // unparsable; anything else falls back to H.264
                // (stream/hls.md D7).
                None if crate::muxer::init_video_codec(&init)
                    == Some(crate::frame::VideoCodec::H265) =>
                {
                    (HEVC_FALLBACK_CODEC.to_string(), FALLBACK_BANDWIDTH)
                }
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
        // One snapshot, used both to size `PART-TARGET` and to render the
        // rows it must cover. A plain-HLS camera advertises no parts at all:
        // the rows would promise a live edge whose `PART-TARGET` was never
        // published, and the parts route is a live-buffer artefact its
        // players never fetch.
        let parts = if self.low_latency() {
            self.parts.lock().iter().cloned().collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut out = String::with_capacity(512);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:6\n");
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            self.target_duration_seconds.max(1)
        ));
        // Low-latency control (stream/hls.md D1): the playlist handler
        // supports `_HLS_msn`/`_HLS_part` long-poll, and PART-HOLD-BACK is
        // the spec's floor of three part targets — how far behind the live
        // edge a player should start.
        if let Some(configured) = self.part_target {
            // Taken over the very parts this playlist renders, so no part can
            // slip in between reading the ceiling and writing the rows, and
            // so an old anomaly stops inflating the target the moment it
            // leaves the buffer.
            let widest = parts
                .iter()
                .map(|p| p.duration)
                .max()
                .unwrap_or(Duration::ZERO);
            // Deliberately uncapped. Clamping this to TARGETDURATION traded
            // one violation for another — a part wider than a segment then
            // rendered above the ceiling its own playlist advertised — and
            // the runaway it was meant to stop is already gone: the maximum
            // is taken over the parts being rendered, so it falls back as
            // soon as an anomaly leaves the buffer instead of latching.
            let part_target = configured.max(widest).as_secs_f64();
            out.push_str(&format!(
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3}\n",
                part_target * 3.0
            ));
            out.push_str(&format!("#EXT-X-PART-INF:PART-TARGET={part_target:.3}\n"));
        }
        // Monotonic per-camera counter (RFC 8216 §6.2.2): the count of
        // entries evicted from the window, never a per-recording sequence
        // (those restart at 0 on a recording switch and would decrease).
        out.push_str(&format!(
            "#EXT-X-MEDIA-SEQUENCE:{}\n",
            snapshot.media_sequence_base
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
        let current = snapshot.current_recording_id;
        render_segment_entries(&mut out, &snapshot.entries, &parts, |rid| {
            if current == Some(rid) {
                "init.m4s".to_string()
            } else {
                format!("init.m4s?rec={rid}")
            }
        });
        // The segment still being recorded has no `EXTINF` yet, but its parts
        // are already fetchable — that is the whole latency win. Emit them
        // after the last complete segment, then hint the one being muxed now
        // so a player can issue its request before it exists.
        // Selected by the segment the newest buffered part belongs to, not
        // by "whatever the window does not cover". Those agree only while the
        // window is current, and it is fed by a lossy broadcast on another
        // task: a late or dropped `SegmentWritten` otherwise ran two
        // segments' parts together with no `EXTINF` between them and hinted
        // an index spanning both, which no fetch can ever satisfy.
        let open: Vec<&MediaPart> = parts
            .last()
            .map(|newest| (newest.recording_id, newest.segment_sequence))
            .filter(|(rid, seq)| {
                !snapshot
                    .entries
                    .iter()
                    .any(|e| e.recording_id == *rid && e.sequence == *seq)
            })
            .map(|key| {
                parts
                    .iter()
                    .filter(|p| (p.recording_id, p.segment_sequence) == key)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(first) = open.first() {
            for part in &open {
                out.push_str(&render_part(part));
            }
            let next = open.len() as u32;
            out.push_str(&format!(
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/{}.{}.m4s?rec={}\"\n",
                first.segment_sequence, next, first.recording_id
            ));
        }
        out
    }

    /// Render the time-range VOD playlist for `[start, end)` — historical
    /// playback (stream/hls.md "Time-range VOD playlists", D6). The live
    /// window is bypassed entirely: segment rows come straight from
    /// `SegmentRepo::list_for_camera_in_window`, ordered
    /// `(recording_id, sequence)` exactly as the live window is, with the
    /// identical discontinuity + per-recording `#EXT-X-MAP` machinery. Every
    /// MAP carries an explicit `?rec=` — a VOD playlist has no "current"
    /// recording for the bare `init.m4s` shorthand to name.
    pub async fn vod_playlist(
        &self,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<String, StreamError> {
        let rows = self
            .segments_repo
            .list_for_camera_in_window(
                self.camera_id,
                SegmentWindow {
                    from: start,
                    to: end,
                },
                VOD_SEGMENT_LIMIT,
                0,
            )
            .await?;
        let mut entries: Vec<WindowEntry> = rows
            .into_iter()
            .map(|seg| WindowEntry {
                recording_id: seg.recording_id,
                sequence: seg.sequence,
                duration_seconds: seg.duration_seconds,
                storage_key: seg.storage_key,
            })
            .collect();
        // Media order: recording ids are UUIDv7 (time-sortable) and sequences
        // restart at 0 per recording — same ordering rule as the live window.
        entries.sort_by_key(|e| (e.recording_id, e.sequence));

        // TARGETDURATION: the max EXTINF in the range, rounded up, min 1.
        let max_duration = entries
            .iter()
            .map(|e| e.duration_seconds)
            .fold(0.0_f64, f64::max);
        // Durations are small non-negative floats; ceil then clamp into u32.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let target_duration = (max_duration.ceil().clamp(1.0, f64::from(u32::MAX))) as u32;

        let mut out = String::with_capacity(256 + entries.len() * 96);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:6\n");
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{target_duration}\n"));
        // Always 0: VOD playlists are self-contained, so the media sequence
        // carries no cross-reload meaning. No DISCONTINUITY-SEQUENCE either —
        // nothing has slid out of a finite playlist.
        out.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
        // VOD has no live edge, so no parts: a completed range is fetched whole.
        render_segment_entries(&mut out, &entries, &[], |rid| format!("init.m4s?rec={rid}"));
        out.push_str("#EXT-X-ENDLIST\n");
        Ok(out)
    }

    /// Fetch the bytes for the segment identified by the exact
    /// `(recording_id, sequence)` pair (stream/hls.md D8 — per-recording
    /// sequences restart at 0, so a bare sequence does not name a segment).
    pub async fn segment_bytes(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Bytes>, StreamError> {
        let storage_key = {
            let snapshot = self.state.load();
            snapshot
                .entries
                .iter()
                .find(|e| e.recording_id == recording_id && e.sequence == sequence)
                .map(|e| e.storage_key.clone())
        };
        // If the segment isn't in the live window, fall back to a DB lookup
        // by the same (recording, sequence) pair (this lets viewers seek a
        // few seconds behind without us holding everything in memory).
        let key_str = match storage_key {
            Some(k) => k,
            None => match self.find_in_db(recording_id, sequence).await? {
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

    async fn find_in_db(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<String>, StreamError> {
        // Point read on the unique (recording_id, sequence) index — bounded
        // query cost at any playback depth, so VOD seeks arbitrarily far back
        // resolve without a window-style scan cap (stream/hls.md D3, D6).
        Ok(self
            .segments_repo
            .get_by_recording_and_sequence(recording_id, sequence)
            .await?
            .filter(|s| s.camera_id == self.camera_id)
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
            // Camera ownership is checked exactly as on the segment path
            // (stream/hls.md D8 / init resolution): a recording belonging to
            // a different camera than this route names is a 404 — one
            // camera's URL space must never serve another camera's bytes,
            // and an init is the decoder configuration, so a 200 here would
            // have players decode against foreign parameter sets.
            Some(rec) if rec.camera_id == self.camera_id => {
                if let Some(key) = rec.init_storage_key {
                    return Ok(Some(key));
                }
                // Legacy NULL init key: fall through to key surgery.
            }
            // Unknown recording, or another camera's: no init to serve.
            _ => return Ok(None),
        }

        // Fallback for legacy rows: derive from a window entry of THIS
        // recording (the oldest entry when the id is the current recording).
        // No entry of the requested recording — or an entry whose key lacks
        // the "/seg-" shape — is a 404, never another recording's init:
        // serving a different recording's decoder configuration with a 200
        // would have players decode against the wrong parameter sets
        // (stream/hls.md init resolution).
        let entry_key = {
            let state = self.state.load();
            state
                .entries
                .iter()
                .find(|e| e.recording_id == rid)
                .map(|e| e.storage_key.clone())
        };
        // Storage key prefix: cameras/<camera_id>/segments/recording-<rid>/seg-...
        // The recorder writes init.m4s under .../recording-<rid>/init.m4s.
        Ok(entry_key
            .as_deref()
            .and_then(|key| key.rsplit_once("/seg-"))
            .map(|(prefix, _)| format!("{prefix}/init.m4s")))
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

/// One `EXT-X-PART` row. `INDEPENDENT=YES` is emitted only for a part that
/// begins with a keyframe — claiming it otherwise tells a player it can
/// start decoding where it cannot.
fn render_part(part: &MediaPart) -> String {
    let independent = if part.independent {
        ",INDEPENDENT=YES"
    } else {
        ""
    };
    format!(
        "#EXT-X-PART:DURATION={:.3},URI=\"parts/{}.{}.m4s?rec={}\"{}\n",
        part.duration.as_secs_f64(),
        part.segment_sequence,
        part.index,
        part.recording_id,
        independent
    )
}

/// Render the window's segments. `parts` supplies the `EXT-X-PART` rows that
/// precede each complete segment's `EXTINF` — a player at the live edge
/// fetches those instead of waiting for the segment. It is empty for VOD
/// playlists, which have no live edge and must not advertise parts.
fn render_segment_entries(
    out: &mut String,
    entries: &[WindowEntry],
    parts: &[MediaPart],
    map_uri: impl Fn(RecordingId) -> String,
) {
    let mut prev_recording: Option<RecordingId> = None;
    for entry in entries {
        if prev_recording != Some(entry.recording_id) {
            if prev_recording.is_some() {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            out.push_str(&format!(
                "#EXT-X-MAP:URI=\"{}\"\n",
                map_uri(entry.recording_id)
            ));
            prev_recording = Some(entry.recording_id);
        }
        for part in parts.iter().filter(|p| {
            p.recording_id == entry.recording_id && p.segment_sequence == entry.sequence
        }) {
            out.push_str(&render_part(part));
        }
        out.push_str(&format!("#EXTINF:{:.3},\n", entry.duration_seconds));
        // Sequences restart at 0 per recording, so the URI must carry the
        // recording to be unambiguous across a switch (stream/hls.md D8).
        out.push_str(&format!(
            "segments/{}.m4s?rec={}\n",
            entry.sequence, entry.recording_id
        ));
    }
}

impl LivePartSink for HlsAssembler {
    fn publish_part(&self, part: MediaPart) {
        // A camera that never opted in still muxes parts (that is how a
        // segment is built) but must not buffer or serve them: its playlist
        // advertises none, so a live parts surface for it is memory nobody
        // can address.
        if !self.low_latency() {
            return;
        }
        let cursor = self.cursor_for(&self.state.load(), &part);
        {
            let mut parts = self.parts.lock();
            parts.push_back(part);
            // Bound the buffer by *segments*, not parts: a camera with a
            // short part target keeps proportionally more of them, which is
            // exactly the memory the hold-back window needs.
            let newest: Vec<(RecordingId, u64)> = {
                let mut seen: Vec<(RecordingId, u64)> = Vec::new();
                for p in parts.iter().rev() {
                    let key = (p.recording_id, p.segment_sequence);
                    if seen.contains(&key) {
                        continue;
                    }
                    if seen.len() == PART_RETAIN_SEGMENTS {
                        break;
                    }
                    seen.push(key);
                }
                seen
            };
            parts.retain(|p| newest.contains(&(p.recording_id, p.segment_sequence)));
        }
        // Blocking reloads park on this; send_replace never fails and never
        // blocks even with no receivers.
        self.part_signal.send_replace(cursor);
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
            .route("/streams/{camera_id}/vod.m3u8", get(vod_handler))
            .route("/streams/{camera_id}/init.m4s", get(init_handler))
            .route(
                "/streams/{camera_id}/segments/{filename}",
                get(segment_handler),
            )
            .route("/streams/{camera_id}/parts/{filename}", get(part_handler))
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
    Query(query): Query<PlaylistQuery>,
) -> Result<Response, StatusCode> {
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    // Blocking reload is an LL-HLS facility. A plain-HLS playlist never
    // advertises `CAN-BLOCK-RELOAD`, so a directive here is a client talking
    // to the wrong camera — answered as the bad request it is, not by
    // parking the connection for six seconds.
    if !assembler.low_latency() && query.has_directive() {
        return Ok((
            StatusCode::BAD_REQUEST,
            "this camera does not serve low-latency HLS (cameras.*.llhls)",
        )
            .into_response());
    }
    match query.blocking_target(
        assembler.max_blocking_media_sequence(),
        assembler.max_parts_per_segment(),
    ) {
        Err(msg) => return Ok((StatusCode::BAD_REQUEST, msg).into_response()),
        // A hold that expires without the part arriving is Service
        // Unavailable, not a stale 200 (RFC 8216bis §6.2.5.2). A player that
        // gets the playlist back without the part it asked for cannot tell
        // "not yet" from "never", and the retry it should make is exactly
        // what a 503 asks for.
        Ok(Some(target)) if !assembler.await_part(target).await => {
            counter!("falcon_hls_blocking_reload_expired_total",
                "camera" => camera_id.to_string())
            .increment(1);
            return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        Ok(_) => {}
    }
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

/// Blocking-reload query for `GET /streams/{camera_id}/playlist.m3u8`
/// (RFC 8216bis "Blocking Playlist Reload"). `_HLS_msn` names a media
/// sequence number and the optional `_HLS_part` a part within it; the
/// handler holds the request until that part exists.
#[derive(Debug, serde::Deserialize)]
struct PlaylistQuery {
    #[serde(rename = "_HLS_msn")]
    hls_msn: Option<u64>,
    #[serde(rename = "_HLS_part")]
    hls_part: Option<u32>,
}

impl PlaylistQuery {
    /// Whether the request carries any blocking-reload directive at all.
    fn has_directive(&self) -> bool {
        self.hls_msn.is_some() || self.hls_part.is_some()
    }

    /// The position to wait for, or `None` for an ordinary non-blocking
    /// reload.
    ///
    /// `Err` is a 400. RFC 8216bis §6.2.5.2 requires one for `_HLS_part`
    /// without `_HLS_msn` — a part index with no segment to index into — and
    /// asks for one when a directive reaches beyond what the server could
    /// produce next. Both bounds matter rather than just the sequence one:
    /// `/streams/*` is unauthenticated by design
    /// ([../operations/reverse-proxy.md]), so any directive left unbounded
    /// lets a client park a request for the whole blocking cap, as often as
    /// it likes, by naming a position that will never arrive.
    fn blocking_target(
        &self,
        max_media_sequence: u64,
        max_parts_per_segment: u32,
    ) -> Result<Option<PartCursor>, &'static str> {
        let Some(media_sequence) = self.hls_msn else {
            if self.hls_part.is_some() {
                return Err("_HLS_part requires _HLS_msn");
            }
            return Ok(None);
        };
        if media_sequence > max_media_sequence {
            return Err("_HLS_msn is beyond the next expected media sequence number");
        }
        // An in-range `_HLS_msn` with an absurd `_HLS_part` parks just as
        // hard as an out-of-range sequence number did: the cursor is simply
        // never reached. The spec bounds the Part Index for the same reason
        // it bounds the sequence number.
        let part_index = self.hls_part.unwrap_or(0);
        if part_index > max_parts_per_segment {
            return Err("_HLS_part is beyond the parts a segment can hold");
        }
        Ok(Some(PartCursor {
            media_sequence,
            part_index,
        }))
    }
}

/// Query for `GET /streams/{camera_id}/vod.m3u8`. Both parameters are
/// required RFC 3339 instants with an explicit offset, bounding the
/// half-open `[start, end)` range the playlist covers (stream/hls.md
/// "Time-range VOD playlists").
#[derive(Debug, serde::Deserialize)]
struct VodQuery {
    start: String,
    end: String,
}

#[instrument(skip(registry))]
async fn vod_handler(
    State(registry): State<HlsRegistry>,
    Path(camera_id): Path<CameraId>,
    Query(query): Query<VodQuery>,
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
    match assembler.vod_playlist(start, end).await {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
                (header::CACHE_CONTROL, "max-age=60"),
            ],
            body,
        )
            .into_response(),
        Err(e) => {
            error!(%camera_id, error = %e, "vod playlist generation failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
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

/// Query for `GET /streams/{camera_id}/segments/{filename}`. `rec` names the
/// recording the sequence belongs to and is **required**: per-recording
/// sequences restart at 0, so only the exact `(recording, sequence)` pair
/// identifies a segment (stream/hls.md D8). Playlists are server-generated
/// and always emit it; a bare-sequence request is a 404.
#[derive(Debug, Default, serde::Deserialize)]
struct SegmentQuery {
    rec: Option<String>,
}

/// `GET /streams/{camera_id}/parts/{sequence}.{index}.m4s?rec=<recording_id>`
///
/// Serves one LL-HLS part from the in-memory live buffer. A part that has
/// aged out is a 404 rather than a fetch from storage: parts are never
/// stored, and the segment carrying the same bytes is already in the
/// playlist for a client that far behind.
///
/// `no-cache`, unlike the segment route's `max-age=3600` — a part is a
/// live-edge artefact whose URI stops resolving once it ages out, so a
/// cached copy would outlive the resource.
#[instrument(skip(registry))]
async fn part_handler(
    State(registry): State<HlsRegistry>,
    Path((camera_id, filename)): Path<(CameraId, String)>,
    Query(query): Query<SegmentQuery>,
) -> Result<Response, StatusCode> {
    // Expected shape: "<sequence>.<index>.m4s". axum 0.8 forbids a literal
    // suffix after a path parameter, so the handler parses it (as the
    // segment route does).
    let stem = filename.strip_suffix(".m4s").ok_or(StatusCode::NOT_FOUND)?;
    let (sequence, index) = stem.split_once('.').ok_or(StatusCode::NOT_FOUND)?;
    let sequence: u64 = sequence.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    let index: u32 = index.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    // Missing or unparseable `rec` → 404, exactly as for segments (D8).
    let recording_id = query
        .rec
        .as_deref()
        .and_then(|rec| rec.parse::<RecordingId>().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    let bytes = assembler
        .part_bytes(recording_id, sequence, index)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "video/iso.segment"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        bytes,
    )
        .into_response())
}

#[instrument(skip(registry))]
async fn segment_handler(
    State(registry): State<HlsRegistry>,
    Path((camera_id, filename)): Path<(CameraId, String)>,
    Query(query): Query<SegmentQuery>,
) -> Result<Response, StatusCode> {
    // Expected shape: "<sequence>.m4s".
    let sequence: u64 = filename
        .strip_suffix(".m4s")
        .and_then(|s| s.parse().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    // Missing or unparseable `rec` → 404 (no bare-sequence resolution, D8).
    let recording_id = query
        .rec
        .as_deref()
        .and_then(|rec| rec.parse::<RecordingId>().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let assembler = registry.get(camera_id).ok_or(StatusCode::NOT_FOUND)?;
    match assembler.segment_bytes(recording_id, sequence).await {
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
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use bytes::Bytes;
    use falcon_core::{CameraId, RecordingId, SegmentId};
    use falcon_db::{
        Pool, Recording, RecordingRepo, Segment, SqlxCameraRepo, SqlxRecordingRepo, SqlxSegmentRepo,
    };
    use falcon_storage::{ContentType, OpendalStorage, Storage, StorageKey};
    use jiff::Timestamp;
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
            started_at: Timestamp::now(),
            duration_seconds: 2.0,
            size_bytes: 10,
            storage_key,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        }
    }

    async fn setup() -> (CameraId, RecordingId, Arc<HlsAssembler>, Arc<dyn Storage>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let rec: Recording = recordings.start(camera_id, Timestamp::now()).await.unwrap();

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
        (camera_id, rec.id, assembler, storage)
    }

    #[tokio::test]
    async fn bootstrap_loads_recent_segments() {
        let (_, _, assembler, _) = setup().await;
        let snap = assembler.snapshot();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].sequence, 0);
        assert_eq!(snap[2].sequence, 2);
    }

    #[tokio::test]
    async fn media_playlist_contains_all_entries() {
        let (_, rec_id, assembler, _) = setup().await;
        let playlist = assembler.media_playlist();
        assert!(playlist.contains("#EXTM3U"));
        assert!(playlist.contains("#EXT-X-VERSION:6"));
        assert!(playlist.contains("#EXT-X-MAP:URI=\"init.m4s\""));
        assert!(playlist.contains(&format!("segments/0.m4s?rec={rec_id}")));
        assert!(playlist.contains(&format!("segments/1.m4s?rec={rec_id}")));
        assert!(playlist.contains(&format!("segments/2.m4s?rec={rec_id}")));
    }

    /// stream/hls.md init resolution: one camera's URL space must never
    /// serve another camera's bytes — the rule the segment path has always
    /// enforced. `GET /streams/{camA}/init.m4s?rec=<camB recording>` must be
    /// a 404, not camera B's decoder configuration with a 200.
    #[tokio::test]
    async fn init_for_another_cameras_recording_is_refused() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_a = CameraId::new();
        let camera_b = CameraId::new();
        insert_camera(&cams, camera_a).await;
        insert_camera(&cams, camera_b).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Camera B owns a recording with a resolvable init segment.
        let rec_b: Recording = recordings.start(camera_b, Timestamp::now()).await.unwrap();
        let init_key = format!(
            "cameras/{camera_b}/segments/recording-{}/init.m4s",
            rec_b.id
        );
        storage
            .put(
                &StorageKey::new(init_key.clone()).unwrap(),
                Bytes::from_static(b"cam-b-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings.set_init_key(rec_b.id, &init_key).await.unwrap();

        // Camera A's assembler must refuse to serve it...
        let assembler_a = HlsAssembler::new(
            camera_a,
            storage.clone(),
            segments.clone(),
            recordings.clone(),
            2,
            4,
        );
        assert_eq!(
            assembler_a.init_bytes_for(rec_b.id).await.unwrap(),
            None,
            "another camera's init must 404, never serve foreign decoder config"
        );

        // ...while camera B's own assembler serves it normally.
        let assembler_b = HlsAssembler::new(camera_b, storage, segments, recordings, 2, 4);
        assert_eq!(
            assembler_b.init_bytes_for(rec_b.id).await.unwrap(),
            Some(Bytes::from_static(b"cam-b-init"))
        );
    }

    #[tokio::test]
    async fn ingest_event_appends_and_truncates_window() {
        let (camera_id, _, assembler, _) = setup().await;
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
        let (camera_id, rec_id, assembler, _) = setup().await;
        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/segments/1.m4s?rec={rec_id}"))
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
        let (camera_id, _rid, assembler, _) = setup().await;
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
        let (camera_id, _, assembler, _) = setup().await;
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
        let rec = recordings.start(camera_id, Timestamp::now()).await.unwrap();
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
        let rec = recordings.start(camera_id, Timestamp::now()).await.unwrap();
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
        let (_camera_id, rec_id, assembler, _) = setup().await;
        // Bootstrap loaded all 3 segments, so (rec, 0) is in the window.
        // Verify by lookup: bytes match the recorded payload.
        let bytes = assembler.segment_bytes(rec_id, 0).await.unwrap().unwrap();
        assert_eq!(&bytes[..], b"seg-0");
        // Sequence beyond what's recorded -> None.
        assert!(assembler.segment_bytes(rec_id, 99).await.unwrap().is_none());
        // Right sequence, wrong recording -> None (stream/hls.md D8).
        assert!(
            assembler
                .segment_bytes(RecordingId::new(), 0)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn handlers_set_correct_content_type() {
        let (camera_id, _, assembler, _) = setup().await;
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
    /// A camera that opted in to LL-HLS (`cameras.*.llhls = true`), with the
    /// 0.5 s part target the config default pins.
    async fn ll_assembler(window_size: usize) -> (CameraId, Arc<HlsAssembler>) {
        let (camera_id, asm) = bare_assembler_with(window_size, true).await;
        (camera_id, asm)
    }

    async fn bare_assembler(window_size: usize) -> (CameraId, Arc<HlsAssembler>) {
        bare_assembler_with(window_size, false).await
    }

    async fn bare_assembler_with(
        window_size: usize,
        low_latency: bool,
    ) -> (CameraId, Arc<HlsAssembler>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let mut built = HlsAssembler::new(camera_id, storage, segments, recordings, 2, window_size);
        if low_latency {
            built = built.with_part_target(Duration::from_millis(500));
        }
        (camera_id, Arc::new(built))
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
            "#EXT-X-MAP:URI=\"init.m4s?rec={rec_a}\"\n#EXTINF:2.000,\nsegments/0.m4s?rec={rec_a}\n"
        )));
        // The switch: discontinuity, then the CURRENT recording's plain MAP,
        // then B's first segment — exact tag ordering.
        assert!(pl.contains(&format!(
            "segments/1.m4s?rec={rec_a}\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"init.m4s\"\n\
             #EXTINF:2.000,\n\
             segments/0.m4s?rec={rec_b}\n"
        )));
        // Both recordings carry sequence 0, but their URIs are distinct: the
        // recording id disambiguates them (stream/hls.md D8) — a bare
        // `segments/0.m4s` would have appeared twice.
        assert!(pl.contains(&format!("segments/0.m4s?rec={rec_a}\n")));
        assert!(pl.contains(&format!("segments/0.m4s?rec={rec_b}\n")));
        assert!(!pl.contains("segments/0.m4s\n"), "no bare-sequence URIs");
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
        let (_, rec_id, assembler, _) = setup().await;
        let pl = assembler.media_playlist();
        // Byte-for-byte the pre-discontinuity format plus the new
        // DISCONTINUITY-SEQUENCE:0 line, the recording-scoped segment URIs
        // (stream/hls.md D8), and a plain (current) MAP.
        let expected = format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-TARGETDURATION:2\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
             #EXT-X-MAP:URI=\"init.m4s\"\n\
             #EXTINF:2.000,\nsegments/0.m4s?rec={rec_id}\n\
             #EXTINF:2.000,\nsegments/1.m4s?rec={rec_id}\n\
             #EXTINF:2.000,\nsegments/2.m4s?rec={rec_id}\n"
        );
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
        let rec_cur = recordings.start(camera_id, Timestamp::now()).await.unwrap();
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
        let rec_old = recordings.start(camera_id, Timestamp::now()).await.unwrap();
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
        let rec_a = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let rec_b = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        assert!(rec_b.id > rec_a.id, "rec_b must sort after rec_a");

        let base = Timestamp::now();
        for (rec_id, seq, offset) in [
            (rec_a.id, 0u64, 0i64),
            (rec_a.id, 1, 1),
            (rec_b.id, 0, 2),
            (rec_b.id, 1, 3),
        ] {
            let key = format!("cameras/{camera_id}/segments/recording-{rec_id}/seg-{seq:08}.m4s");
            let mut seg = make_segment(camera_id, rec_id, seq, key);
            seg.started_at = base + jiff::SignedDuration::from_secs(offset);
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
        assert!(pl.contains(&format!(
            "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.m4s\"\n#EXTINF:2.000,\nsegments/0.m4s?rec={}\n",
            rec_b.id
        )));
    }

    /// stream/hls.md D8: `EXT-X-MEDIA-SEQUENCE` is the monotonic count of
    /// entries evicted from the window. The per-recording sequence of the
    /// first entry — the previous design — DECREASED when the window slid
    /// over a recording boundary (sequences restart at 0 per recording),
    /// violating RFC 8216 §6.2.2.
    #[tokio::test]
    async fn media_sequence_never_decreases_as_window_slides_over_boundary() {
        let (camera_id, asm) = bare_assembler(4).await;
        let rec_a = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let rec_b = RecordingId::from_uuid(uuid::Uuid::from_u128(2));

        fn media_sequence(pl: &str) -> u64 {
            pl.lines()
                .find_map(|l| l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
                .and_then(|v| v.parse().ok())
                .unwrap()
        }

        // Fill the window across the switch: [A0, A1, B0, B1].
        ingest_seg(&asm, camera_id, rec_a, 0);
        ingest_seg(&asm, camera_id, rec_a, 1);
        ingest_seg(&asm, camera_id, rec_b, 0);
        ingest_seg(&asm, camera_id, rec_b, 1);
        let mut last = media_sequence(&asm.media_playlist());
        assert_eq!(last, 0, "nothing evicted yet");

        // Slide the window one entry at a time across the A→B boundary; the
        // media sequence must increment by exactly 1 per eviction and never
        // decrease (it previously dropped to 0 when B0 reached the front).
        for seq in 2..6u64 {
            ingest_seg(&asm, camera_id, rec_b, seq);
            let ms = media_sequence(&asm.media_playlist());
            assert_eq!(ms, last + 1, "one eviction per ingest at capacity");
            last = ms;
        }
        assert_eq!(last, 4);
    }

    /// stream/hls.md D8: with two recordings in the window both carrying a
    /// sequence-0 segment, the handler must resolve the exact
    /// `(recording, sequence)` pair — and a bare-sequence request (no `rec`)
    /// is a 404, not an ambiguous lookup.
    #[tokio::test]
    async fn segment_handler_resolves_exact_recording_and_404s_bare_requests() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Two recordings, each with a sequence-0 segment of distinct bytes.
        let rec_a = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let rec_b = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        assert!(rec_b.id > rec_a.id);
        for (rec_id, body) in [(rec_a.id, "a-seg-0"), (rec_b.id, "b-seg-0")] {
            let key = format!("cameras/{camera_id}/segments/recording-{rec_id}/seg-00000000.m4s");
            storage
                .put(
                    &StorageKey::new(key.clone()).unwrap(),
                    Bytes::from(body.as_bytes().to_vec()),
                    ContentType::new("video/iso.segment"),
                )
                .await
                .unwrap();
            segments
                .insert(&make_segment(camera_id, rec_id, 0, key))
                .await
                .unwrap();
        }

        let assembler = Arc::new(HlsAssembler::new(
            camera_id, storage, segments, recordings, 2, 12,
        ));
        assembler.bootstrap().await.unwrap();

        // Direct resolution: each recording's sequence 0 yields its own bytes
        // (the old bare-sequence window scan returned the OLDEST match for
        // both, making rec_b's segment unreachable).
        let a = assembler.segment_bytes(rec_a.id, 0).await.unwrap().unwrap();
        assert_eq!(&a[..], b"a-seg-0");
        let b = assembler.segment_bytes(rec_b.id, 0).await.unwrap().unwrap();
        assert_eq!(&b[..], b"b-seg-0");

        let registry = HlsRegistry::new();
        registry.register(assembler);
        let app = registry.router();

        // Through the route: ?rec= selects the recording.
        for (rec_id, body) in [(rec_a.id, &b"a-seg-0"[..]), (rec_b.id, &b"b-seg-0"[..])] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/streams/{camera_id}/segments/0.m4s?rec={rec_id}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let got = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(&got[..], body);
        }

        // No rec param → 404 (bare-sequence resolution removed, D8).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/segments/0.m4s"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Unparseable rec → 404.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/streams/{camera_id}/segments/0.m4s?rec=not-a-uuid"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ---- Time-range VOD playlist (S69) tests ----

    /// Two recordings for one camera, seeded in DB + storage with segment
    /// `started_at` spaced 2 s apart starting at `base`: rec_a owns sequences
    /// 0..2 (base+0s, base+2s), rec_b owns 0..2 (base+4s, base+6s). Returns
    /// the registry-backed router plus the ids and the segment repo (for
    /// deletion tests).
    async fn vod_fixture() -> (
        CameraId,
        RecordingId,
        RecordingId,
        jiff::Timestamp,
        Arc<dyn SegmentRepo>,
        axum::Router,
    ) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        let rec_a = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let rec_b = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        assert!(rec_b.id > rec_a.id, "rec_b must sort after rec_a");

        let base = Timestamp::now();
        for (rec_id, seq, offset) in [
            (rec_a.id, 0u64, 0i64),
            (rec_a.id, 1, 2),
            (rec_b.id, 0, 4),
            (rec_b.id, 1, 6),
        ] {
            let key = format!("cameras/{camera_id}/segments/recording-{rec_id}/seg-{seq:08}.m4s");
            storage
                .put(
                    &StorageKey::new(key.clone()).unwrap(),
                    Bytes::from(format!("{rec_id}-{seq}").into_bytes()),
                    ContentType::new("video/iso.segment"),
                )
                .await
                .unwrap();
            let mut seg = make_segment(camera_id, rec_id, seq, key);
            seg.started_at = base + jiff::SignedDuration::from_secs(offset);
            segments.insert(&seg).await.unwrap();
        }

        // Window size 2: only rec_b's segments fit the live window, proving
        // the VOD path does not depend on the window contents.
        let assembler = Arc::new(HlsAssembler::new(
            camera_id,
            storage,
            segments.clone(),
            recordings,
            2,
            2,
        ));
        assembler.bootstrap().await.unwrap();
        let registry = HlsRegistry::new();
        registry.register(assembler);
        (
            camera_id,
            rec_a.id,
            rec_b.id,
            base,
            segments,
            registry.router(),
        )
    }

    fn rfc3339(t: jiff::Timestamp) -> String {
        format!("{:.3}", t)
    }

    async fn get_vod(app: &axum::Router, camera_id: CameraId, query: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/vod.m3u8{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The pinned VOD format across a recording switch: PLAYLIST-TYPE:VOD,
    /// explicit `?rec=` on EVERY MAP (including the first), a discontinuity +
    /// fresh MAP at the boundary, `(recording, sequence)` ordering, ENDLIST —
    /// and no DISCONTINUITY-SEQUENCE (stream/hls.md "Time-range VOD
    /// playlists"). Asserted byte-for-byte.
    #[tokio::test]
    async fn vod_playlist_across_recording_switch_is_pinned_format() {
        let (camera_id, rec_a, rec_b, base, _, app) = vod_fixture().await;
        let query = format!(
            "?start={}&end={}",
            rfc3339(base),
            rfc3339(base + jiff::SignedDuration::from_secs(60))
        );
        let (status, body) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::OK);
        let expected = format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXT-X-TARGETDURATION:2\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-MAP:URI=\"init.m4s?rec={rec_a}\"\n\
             #EXTINF:2.000,\nsegments/0.m4s?rec={rec_a}\n\
             #EXTINF:2.000,\nsegments/1.m4s?rec={rec_a}\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"init.m4s?rec={rec_b}\"\n\
             #EXTINF:2.000,\nsegments/0.m4s?rec={rec_b}\n\
             #EXTINF:2.000,\nsegments/1.m4s?rec={rec_b}\n\
             #EXT-X-ENDLIST\n"
        );
        assert_eq!(body, expected);
        assert!(!body.contains("#EXT-X-DISCONTINUITY-SEQUENCE"));
    }

    /// Content-Type and the bounded Cache-Control pinned by the route table.
    #[tokio::test]
    async fn vod_handler_sets_content_type_and_bounded_cache() {
        let (camera_id, _, _, base, _, app) = vod_fixture().await;
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/streams/{camera_id}/vod.m3u8?start={}&end={}",
                        rfc3339(base),
                        rfc3339(base + jiff::SignedDuration::from_secs(60))
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "max-age=60"
        );
    }

    /// A range whose middle was retention-deleted yields a gap — the missing
    /// time is simply absent from a 200 playlist, never an error
    /// (stream/hls.md "Retention gaps are gaps, not errors").
    #[tokio::test]
    async fn vod_range_over_deleted_footage_yields_gap_not_error() {
        let (camera_id, rec_a, rec_b, base, segments, app) = vod_fixture().await;
        // Retention deletes all of rec_a's segments (the older recording).
        for seq in 0..2u64 {
            let key = format!("cameras/{camera_id}/segments/recording-{rec_a}/seg-{seq:08}.m4s");
            segments.delete_by_storage_key(&key).await.unwrap();
        }
        let query = format!(
            "?start={}&end={}",
            rfc3339(base),
            rfc3339(base + jiff::SignedDuration::from_secs(60))
        );
        let (status, body) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::OK);
        // Only rec_b remains; one recording group, no discontinuity, still a
        // complete VOD playlist.
        assert!(body.contains(&format!("#EXT-X-MAP:URI=\"init.m4s?rec={rec_b}\"\n")));
        assert!(!body.contains(&format!("rec={rec_a}")));
        assert_eq!(body.matches("#EXT-X-DISCONTINUITY\n").count(), 0);
        assert!(body.ends_with("#EXT-X-ENDLIST\n"));
    }

    /// A range with zero segments returns 200 with a well-formed empty VOD
    /// playlist — headers plus ENDLIST, no MAP — while an unknown camera
    /// stays a genuine 404.
    #[tokio::test]
    async fn vod_empty_range_is_200_with_empty_playlist_unknown_camera_404() {
        let (camera_id, _, _, base, _, app) = vod_fixture().await;
        // A range long before any footage.
        let query = format!(
            "?start={}&end={}",
            rfc3339(base - jiff::SignedDuration::from_secs(7200)),
            rfc3339(base - jiff::SignedDuration::from_secs(3600))
        );
        let (status, body) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::OK);
        let expected = "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXT-X-TARGETDURATION:1\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-ENDLIST\n";
        assert_eq!(body, expected);

        // Unknown camera → 404, distinct from the empty-range 200.
        let (status, _) = get_vod(&HlsRegistry::new().router(), CameraId::new(), &query).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The half-open `[start, end)` boundary: a segment starting exactly at
    /// `end` is excluded; one starting exactly at `start` is included.
    #[tokio::test]
    async fn vod_range_is_half_open() {
        let (camera_id, rec_a, rec_b, base, _, app) = vod_fixture().await;
        // [base, base+4s): rec_a's two segments only — rec_b/0 starts exactly
        // at base+4s and must be excluded.
        let query = format!(
            "?start={}&end={}",
            rfc3339(base),
            rfc3339(base + jiff::SignedDuration::from_secs(4))
        );
        let (status, body) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&format!("segments/0.m4s?rec={rec_a}\n")));
        assert!(body.contains(&format!("segments/1.m4s?rec={rec_a}\n")));
        assert!(!body.contains(&format!("rec={rec_b}")));
    }

    /// A span above VOD_MAX_SPAN_SECONDS is a 400 with the pinned message;
    /// exactly the maximum span is accepted (stream/hls.md "Maximum span").
    #[tokio::test]
    async fn vod_span_above_maximum_rejected_with_pinned_message() {
        let (camera_id, _, _, base, _, app) = vod_fixture().await;
        let query = format!(
            "?start={}&end={}",
            rfc3339(base),
            rfc3339(base + jiff::SignedDuration::from_secs(VOD_MAX_SPAN_SECONDS + 1))
        );
        let (status, body) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "vod range exceeds maximum span of 21600 seconds");

        // Exactly the maximum span is fine.
        let query = format!(
            "?start={}&end={}",
            rfc3339(base),
            rfc3339(base + jiff::SignedDuration::from_secs(VOD_MAX_SPAN_SECONDS))
        );
        let (status, _) = get_vod(&app, camera_id, &query).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Parameter validation: missing/unparseable start or end, and
    /// start >= end, are 400s.
    #[tokio::test]
    async fn vod_rejects_missing_unparseable_or_inverted_ranges() {
        let (camera_id, _, _, base, _, app) = vod_fixture().await;
        // Missing params → axum query rejection (400).
        let (status, _) = get_vod(&app, camera_id, "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Unparseable start.
        let (status, _) = get_vod(
            &app,
            camera_id,
            &format!("?start=yesterday&end={}", rfc3339(base)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // start == end.
        let ts = rfc3339(base);
        let (status, body) = get_vod(&app, camera_id, &format!("?start={ts}&end={ts}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "invalid range: start must be before end");
    }

    /// The VOD media URIs resolve through the segment route even when the
    /// pair is far outside the live window — the direct (recording, sequence)
    /// point read, not the window scan (stream/hls.md D6).
    #[tokio::test]
    async fn vod_segment_uris_resolve_beyond_live_window() {
        let (camera_id, rec_a, _, _, _, app) = vod_fixture().await;
        // Window size is 2 → rec_a's segments are NOT in the live window.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/streams/{camera_id}/segments/0.m4s?rec={rec_a}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], format!("{rec_a}-0").as_bytes());
    }

    // -- LL-HLS parts (S79) --------------------------------------------

    fn publish(asm: &HlsAssembler, rid: RecordingId, sequence: u64, index: u32, independent: bool) {
        asm.publish_part(MediaPart {
            recording_id: rid,
            segment_sequence: sequence,
            index,
            duration: Duration::from_millis(500),
            independent,
            bytes: Bytes::from(format!("{rid}-{sequence}-{index}")),
        });
    }

    /// The open-part run is the segment being muxed *now*. It was selected
    /// as "every buffered part the window does not already cover", which is
    /// the same thing only while the window is current — and the window is
    /// fed by a `SegmentWritten` broadcast handled on another task, so it can
    /// lag a segment behind or drop the event outright.
    #[tokio::test]
    async fn a_lagging_segment_event_does_not_advertise_two_segments_of_parts() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        // Segment 1 is muxed and its parts published...
        publish(&asm, rid, 1, 0, true);
        publish(&asm, rid, 1, 1, false);
        // ...and the recorder opens segment 2 before the SegmentWritten event
        // for 1 has been ingested.
        publish(&asm, rid, 2, 0, true);

        let pl = asm.media_playlist();
        assert!(
            pl.contains(&format!(
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/2.1.m4s?rec={rid}\""
            )),
            "the hint must name the next part of the segment being muxed now, and \
             segment 1's parts must not be counted into its index: {pl}"
        );
        assert!(
            !pl.contains("parts/1.0.m4s"),
            "a segment that is no longer being muxed must not be advertised as open: {pl}"
        );
    }

    /// Parts of the segment still being recorded are what a low-latency
    /// player fetches: they appear after the last complete segment, and the
    /// preload hint names the one being muxed right now.
    #[tokio::test]
    async fn open_segment_parts_and_preload_hint_are_advertised() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        publish(&asm, rid, 1, 0, true);
        publish(&asm, rid, 1, 1, false);

        let pl = asm.media_playlist();
        assert!(
            pl.contains(&format!(
                "#EXT-X-PART:DURATION=0.500,URI=\"parts/1.0.m4s?rec={rid}\",INDEPENDENT=YES\n"
            )),
            "{pl}"
        );
        assert!(
            pl.contains(&format!(
                "#EXT-X-PART:DURATION=0.500,URI=\"parts/1.1.m4s?rec={rid}\"\n"
            )),
            "a continuation part must not claim INDEPENDENT: {pl}"
        );
        assert!(
            pl.contains(&format!(
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/1.2.m4s?rec={rid}\"\n"
            )),
            "{pl}"
        );
        // The complete segment keeps its EXTINF; parts do not replace it.
        assert!(
            pl.contains(&format!("#EXTINF:2.000,\nsegments/0.m4s?rec={rid}\n")),
            "{pl}"
        );
    }

    /// Once a segment completes, its parts stay in the playlist ahead of its
    /// `EXTINF` — a player inside PART-HOLD-BACK is still fetching them.
    #[tokio::test]
    async fn parts_of_a_completed_segment_precede_its_extinf() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        publish(&asm, rid, 0, 0, true);
        publish(&asm, rid, 0, 1, false);
        ingest_seg(&asm, camera_id, rid, 0);

        let pl = asm.media_playlist();
        let part_at = pl.find("#EXT-X-PART:").expect("part row");
        let extinf_at = pl.find("#EXTINF:").expect("extinf row");
        assert!(part_at < extinf_at, "parts precede their segment: {pl}");
        assert!(
            !pl.contains("#EXT-X-PRELOAD-HINT"),
            "no segment is open, so nothing is being muxed to hint at: {pl}"
        );
    }

    /// VOD playlists describe finished footage and have no live edge, so
    /// they must never advertise parts or a preload hint.
    #[tokio::test]
    async fn vod_playlists_never_advertise_parts() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        publish(&asm, rid, 0, 0, true);
        ingest_seg(&asm, camera_id, rid, 0);
        let vod = asm
            .vod_playlist(
                Timestamp::now() - jiff::SignedDuration::from_hours(1),
                Timestamp::now() + jiff::SignedDuration::from_hours(1),
            )
            .await
            .unwrap();
        assert!(!vod.contains("#EXT-X-PART"), "{vod}");
        assert!(!vod.contains("#EXT-X-PRELOAD-HINT"), "{vod}");
    }

    /// The buffer is bounded by segments, so a long-running camera cannot
    /// grow it without limit — parts live only in memory, and an unbounded
    /// buffer would be a slow leak per camera.
    #[tokio::test]
    async fn the_part_buffer_is_bounded_by_retained_segments() {
        let (_, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        for sequence in 0..20u64 {
            for index in 0..4u32 {
                publish(&asm, rid, sequence, index, index == 0);
            }
        }
        assert_eq!(
            asm.parts.lock().len(),
            PART_RETAIN_SEGMENTS * 4,
            "only the newest {PART_RETAIN_SEGMENTS} segments' parts are kept"
        );
        assert!(
            asm.part_bytes(rid, 19, 0).is_some(),
            "the newest segment's parts are fetchable"
        );
        assert!(
            asm.part_bytes(rid, 0, 0).is_none(),
            "an aged-out part is gone, not fetched from storage"
        );
    }

    /// A blocking reload parks until the requested part exists. Without
    /// this the client polls, and polling is the latency LL-HLS exists to
    /// remove.
    #[tokio::test]
    async fn a_blocking_reload_parks_until_the_part_is_published() {
        let (_, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let waiter = {
            let asm = asm.clone();
            tokio::spawn(async move {
                asm.await_part(PartCursor {
                    media_sequence: 0,
                    part_index: 2,
                })
                .await;
            })
        };

        // Parts before the target must not release it.
        publish(&asm, rid, 0, 0, true);
        publish(&asm, rid, 0, 1, false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !waiter.is_finished(),
            "an earlier part must not release the wait"
        );

        publish(&asm, rid, 0, 2, false);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the awaited part must release the wait")
            .unwrap();
    }

    /// A client asking for a position already past must not park — that is
    /// how a client that fell behind catches up instead of hanging.
    #[tokio::test]
    async fn a_blocking_reload_for_a_past_position_returns_at_once() {
        let (_, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        publish(&asm, rid, 0, 0, true);
        publish(&asm, rid, 0, 1, false);
        tokio::time::timeout(
            Duration::from_millis(200),
            asm.await_part(PartCursor {
                media_sequence: 0,
                part_index: 0,
            }),
        )
        .await
        .expect("a past position must not block");
    }

    /// The part route serves from the live buffer and 404s anything it
    /// cannot name — a missing `rec`, a malformed filename, or a part that
    /// has aged out (D8's addressing rule applies to parts unchanged).
    #[tokio::test]
    async fn part_route_serves_live_parts_and_404s_everything_else() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        publish(&asm, rid, 3, 1, false);
        let registry = HlsRegistry::new();
        registry.register(asm.clone());
        let app = registry.router();

        let get = |uri: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let ok = get(format!("/streams/{camera_id}/parts/3.1.m4s?rec={rid}")).await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache",
            "a part's URI stops resolving when it ages out, so it must not be cached"
        );
        let body = axum::body::to_bytes(ok.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], format!("{rid}-3-1").as_bytes());

        for uri in [
            format!("/streams/{camera_id}/parts/3.1.m4s"),
            format!("/streams/{camera_id}/parts/3.m4s?rec={rid}"),
            format!("/streams/{camera_id}/parts/3.9.m4s?rec={rid}"),
            format!("/streams/{camera_id}/parts/nonsense?rec={rid}"),
        ] {
            assert_eq!(
                get(uri.clone()).await.status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
    }

    /// Regression pin for the live media playlist's exact bytes, across a
    /// recording switch included: the VOD renderer (S69) and the LL-HLS part
    /// rows (S79) share this renderer, and neither may disturb what a plain
    /// player sees.
    ///
    /// **Renegotiated by S79**, deliberately and once: the playlist gained
    /// EXT-X-SERVER-CONTROL and EXT-X-PART-INF, which every conforming
    /// player ignores if it does not implement low latency. Nothing else
    /// about the segment rows changed — the pin exists to make exactly that
    /// checkable.
    #[tokio::test]
    async fn live_playlist_bytes_are_pinned_across_a_recording_switch() {
        let (camera_id, asm) = bare_assembler(12).await;
        let rec_a = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let rec_b = RecordingId::from_uuid(uuid::Uuid::from_u128(2));
        ingest_seg(&asm, camera_id, rec_a, 0);
        ingest_seg(&asm, camera_id, rec_a, 1);
        ingest_seg(&asm, camera_id, rec_b, 0);
        ingest_seg(&asm, camera_id, rec_b, 1);
        let expected = format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-TARGETDURATION:2\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
             #EXT-X-MAP:URI=\"init.m4s?rec={rec_a}\"\n\
             #EXTINF:2.000,\nsegments/0.m4s?rec={rec_a}\n\
             #EXTINF:2.000,\nsegments/1.m4s?rec={rec_a}\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"init.m4s\"\n\
             #EXTINF:2.000,\nsegments/0.m4s?rec={rec_b}\n\
             #EXTINF:2.000,\nsegments/1.m4s?rec={rec_b}\n"
        );
        assert_eq!(asm.media_playlist(), expected);
    }

    /// The opt-in adds the two low-latency headers and nothing else.
    ///
    /// Diffed against the plain playlist rather than asserted whole, so what
    /// is pinned is the claim [stream/hls.md] D1 makes — LL-HLS is *additive*
    /// — rather than a second wall of bytes that could drift from the first.
    #[tokio::test]
    async fn live_playlist_adds_only_ll_tags_when_enabled() {
        let rec = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        let (plain_cam, plain) = bare_assembler(12).await;
        ingest_seg(&plain, plain_cam, rec, 0);
        let plain_body = plain.media_playlist();

        let (ll_cam, ll) = ll_assembler(12).await;
        ingest_seg(&ll, ll_cam, rec, 0);
        let ll_body = ll.media_playlist();

        let added: Vec<&str> = ll_body
            .lines()
            .filter(|line| !plain_body.lines().any(|p| p == *line))
            .collect();
        assert_eq!(
            added,
            vec![
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.500",
                "#EXT-X-PART-INF:PART-TARGET=0.500",
            ],
            "llhls must only add low-latency headers:\n{ll_body}"
        );
        assert!(
            !plain_body.contains("EXT-X-PART"),
            "a camera with llhls off must advertise no parts: {plain_body}"
        );
    }

    /// RFC 8216bis §6.2.5.2, the three rules the handler owes a client.
    ///
    /// The bound on `_HLS_msn` is the load-bearing one: `/streams/*` is
    /// unauthenticated by design ([operations/reverse-proxy.md]), so without
    /// it any client parks a connection for the full six-second cap by
    /// naming a sequence number that will not exist for years.
    #[tokio::test]
    async fn blocking_reload_directives_are_validated_per_spec() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        let registry = HlsRegistry::new();
        registry.register(asm.clone());
        let app = registry.router();
        let get = |uri: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        assert_eq!(
            get(format!("/streams/{camera_id}/playlist.m3u8?_HLS_part=2"))
                .await
                .status(),
            StatusCode::BAD_REQUEST,
            "_HLS_part without _HLS_msn MUST be a 400"
        );
        assert_eq!(
            get(format!(
                "/streams/{camera_id}/playlist.m3u8?_HLS_msn=18446744073709551615"
            ))
            .await
            .status(),
            StatusCode::BAD_REQUEST,
            "an _HLS_msn far beyond the live edge must be refused, not parked on"
        );
        // Within last + 2 the request is legitimate; it simply times out
        // here because nothing publishes, and a timeout is a 503.
        let started = std::time::Instant::now();
        assert_eq!(
            get(format!("/streams/{camera_id}/playlist.m3u8?_HLS_msn=2"))
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a hold that expires without the part is a 503, not a stale 200"
        );
        assert!(
            started.elapsed() >= Duration::from_secs(5),
            "it really held"
        );
    }

    /// A plain-HLS camera never advertises CAN-BLOCK-RELOAD, so a directive
    /// aimed at one is a client error rather than six seconds of held
    /// connection.
    #[tokio::test]
    async fn a_plain_camera_refuses_blocking_reload_directives() {
        let (camera_id, asm) = bare_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        let registry = HlsRegistry::new();
        registry.register(asm.clone());
        let app = registry.router();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/streams/{camera_id}/playlist.m3u8?_HLS_msn=1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// RFC 8216bis §4.4.4.9 at the level it is actually observable: no
    /// `EXT-X-PART` row in a rendered playlist may declare a DURATION above
    /// the `PART-TARGET` that same playlist advertises.
    ///
    /// Asserted on the playlist rather than on the cutter because that is
    /// where the promise is made. The recorder cuts early to keep parts near
    /// the configured target, but it cannot always reach it — a camera
    /// slower than the target cannot cut a part shorter than one frame — so
    /// the assembler widens `PART-TARGET` to cover what was really
    /// published. Either mechanism failing shows up here.
    #[tokio::test]
    async fn no_part_row_exceeds_the_playlists_own_part_target() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        // A part far wider than the 0.5s configured target, as a camera
        // slower than its part target would produce.
        asm.publish_part(MediaPart {
            recording_id: rid,
            segment_sequence: 1,
            index: 0,
            duration: Duration::from_millis(1800),
            independent: true,
            bytes: Bytes::from_static(b"x"),
        });
        let pl = asm.media_playlist();

        let target: f64 = pl
            .lines()
            .find_map(|l| l.strip_prefix("#EXT-X-PART-INF:PART-TARGET="))
            .expect("an LL playlist must advertise PART-TARGET")
            .parse()
            .unwrap();
        let durations: Vec<f64> = pl
            .lines()
            .filter_map(|l| l.strip_prefix("#EXT-X-PART:DURATION="))
            .map(|rest| rest.split(',').next().unwrap().parse().unwrap())
            .collect();
        assert!(!durations.is_empty(), "expected part rows:\n{pl}");
        for d in &durations {
            assert!(
                *d <= target,
                "EXT-X-PART:DURATION={d} exceeds PART-TARGET={target}:\n{pl}"
            );
        }
    }

    /// `PART-TARGET` follows the buffer it is rendering, in both directions.
    ///
    /// It widens to cover what was published — a camera slower than its part
    /// target cannot cut a part shorter than one frame — but an earlier
    /// version latched the widest part ever seen into an atomic that was
    /// never reset. One anomalous part then pinned `PART-TARGET` (and
    /// `PART-HOLD-BACK`, three times it) at that value for the assembler's
    /// whole life, across recording switches, telling players to start
    /// minutes behind live and putting every ordinary part below the spec's
    /// 85% floor.
    #[tokio::test]
    async fn part_target_follows_the_buffer_back_down() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        let target_of = |pl: &str| -> f64 {
            pl.lines()
                .find_map(|l| l.strip_prefix("#EXT-X-PART-INF:PART-TARGET="))
                .expect("an LL playlist advertises PART-TARGET")
                .parse()
                .unwrap()
        };

        asm.publish_part(MediaPart {
            recording_id: rid,
            segment_sequence: 1,
            index: 0,
            duration: Duration::from_secs(300),
            independent: true,
            bytes: Bytes::from_static(b"x"),
        });
        let inflated = target_of(&asm.media_playlist());
        assert!(
            inflated >= 300.0,
            "PART-TARGET must cover the widest part on show, got {inflated}"
        );

        // Push the anomaly out of the retained window; the target must come
        // back down rather than staying latched.
        for seq in 2..=6u64 {
            asm.publish_part(MediaPart {
                recording_id: rid,
                segment_sequence: seq,
                index: 0,
                duration: Duration::from_millis(500),
                independent: true,
                bytes: Bytes::from_static(b"x"),
            });
        }
        let settled = target_of(&asm.media_playlist());
        assert!(
            (settled - 0.5).abs() < f64::EPSILON,
            "PART-TARGET must follow the buffer back down, got {settled}"
        );
    }

    /// A part wider than the playlist's own `TARGETDURATION` must still be
    /// covered by `PART-TARGET`.
    ///
    /// Capping the advertised target at `TARGETDURATION` looked like prudence
    /// and broke the invariant it was protecting: the playlist rendered
    /// `PART-TARGET=1` above an `EXT-X-PART:DURATION=2.000`.
    #[tokio::test]
    async fn part_target_covers_a_part_wider_than_the_target_duration() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let asm = Arc::new(
            HlsAssembler::new(camera_id, storage, segments, recordings, 1, 12)
                .with_part_target(Duration::from_millis(500)),
        );
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        asm.publish_part(MediaPart {
            recording_id: rid,
            segment_sequence: 1,
            index: 0,
            duration: Duration::from_millis(2000),
            independent: true,
            bytes: Bytes::from_static(b"x"),
        });
        let pl = asm.media_playlist();
        let target: f64 = pl
            .lines()
            .find_map(|l| l.strip_prefix("#EXT-X-PART-INF:PART-TARGET="))
            .unwrap()
            .parse()
            .unwrap();
        for d in pl
            .lines()
            .filter_map(|l| l.strip_prefix("#EXT-X-PART:DURATION="))
            .map(|r| r.split(',').next().unwrap().parse::<f64>().unwrap())
        {
            assert!(
                d <= target,
                "DURATION={d} exceeds PART-TARGET={target}:\n{pl}"
            );
        }
    }

    /// A camera that never opted in must not buffer or serve parts: its
    /// playlist advertises none, so a live parts surface for it is memory
    /// nobody can address and a route nobody is told about.
    #[tokio::test]
    async fn a_plain_camera_buffers_no_parts() {
        let (_, asm) = bare_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        publish(&asm, rid, 3, 0, true);
        assert!(
            asm.part_bytes(rid, 3, 0).is_none(),
            "llhls off must not retain parts in memory"
        );
    }

    /// An in-range `_HLS_msn` with an absurd `_HLS_part` parks exactly as
    /// hard as an out-of-range sequence number did — the cursor is simply
    /// never reached — so the spec bounds the part index too.
    #[tokio::test]
    async fn an_unreachable_part_index_is_refused_rather_than_parked_on() {
        let (camera_id, asm) = ll_assembler(12).await;
        let rid = RecordingId::from_uuid(uuid::Uuid::from_u128(1));
        ingest_seg(&asm, camera_id, rid, 0);
        let registry = HlsRegistry::new();
        registry.register(asm.clone());
        let app = registry.router();
        let started = std::time::Instant::now();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!(
                        "/streams/{camera_id}/playlist.m3u8?_HLS_msn=0&_HLS_part=4294967295"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an unreachable part index must be refused, not held for the blocking cap"
        );
    }

    /// stream/hls.md init resolution: the legacy (pre-0004, NULL init key)
    /// fallback must be keyed off a window entry belonging to THAT recording.
    /// When the window holds only a different recording's entries, the answer
    /// is 404 — never a 200 with another recording's init bytes.
    #[tokio::test]
    async fn legacy_null_init_never_serves_another_recordings_init() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // A legacy recording with NULL init key and NO window entries.
        let rec_legacy = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        assert_eq!(rec_legacy.init_storage_key, None);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        // Another recording fills the window, with its init present in
        // storage at the derivable location (the wrong-recording bytes the
        // old `.or_else(entries.first())` fallback would have served).
        let rec_other = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        let other_seg_key = format!(
            "cameras/{camera_id}/segments/recording-{}/seg-00000000.m4s",
            rec_other.id
        );
        storage
            .put(
                &StorageKey::new(other_seg_key.clone()).unwrap(),
                Bytes::from_static(b"other-seg"),
                ContentType::new("video/iso.segment"),
            )
            .await
            .unwrap();
        segments
            .insert(&make_segment(camera_id, rec_other.id, 0, other_seg_key))
            .await
            .unwrap();
        let other_init = format!(
            "cameras/{camera_id}/segments/recording-{}/init.m4s",
            rec_other.id
        );
        storage
            .put(
                &StorageKey::new(other_init).unwrap(),
                Bytes::from_static(b"other-init"),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();

        let assembler = HlsAssembler::new(camera_id, storage, segments, recordings, 2, 4);
        assembler.bootstrap().await.unwrap();

        // The legacy recording has no window entry of its own → 404, not
        // rec_other's init with a 200.
        assert!(
            assembler
                .init_bytes_for(rec_legacy.id)
                .await
                .unwrap()
                .is_none(),
            "must not serve another recording's init segment"
        );
    }

    // ---- HEVC codec strings in the master playlist (S61) ----

    /// Assembler whose current recording's init segment is exactly `init`.
    async fn assembler_with_init(init: Bytes) -> Arc<HlsAssembler> {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let camera_id = CameraId::new();
        insert_camera(&cams, camera_id).await;
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let rec = recordings.start(camera_id, Timestamp::now()).await.unwrap();
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let seg_key = format!(
            "cameras/{camera_id}/segments/recording-{}/seg-00000000.m4s",
            rec.id
        );
        segments
            .insert(&make_segment(camera_id, rec.id, 0, seg_key))
            .await
            .unwrap();
        let init_key = format!("cameras/{camera_id}/segments/recording-{}/init.m4s", rec.id);
        storage
            .put(
                &StorageKey::new(init_key.clone()).unwrap(),
                init,
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
        recordings.set_init_key(rec.id, &init_key).await.unwrap();
        let assembler = Arc::new(HlsAssembler::new(
            camera_id, storage, segments, recordings, 2, 4,
        ));
        assembler.bootstrap().await.unwrap();
        assembler
    }

    fn h265_annexb(nal: &[u8]) -> Bytes {
        let mut out = vec![0u8, 0, 0, 1];
        out.extend_from_slice(nal);
        Bytes::from(out)
    }

    #[tokio::test]
    async fn master_playlist_derives_hevc_codec_from_init() {
        use crate::muxer::{Mp4SegmentMuxer, SegmentMuxer as _};
        use crate::test_helpers::h265 as ps;
        // A real HEVC init segment built by the production muxer.
        let params = crate::frame::StreamParameters {
            video_codec: Some(crate::frame::VideoCodec::H265),
            sps: vec![h265_annexb(&ps::SPS)],
            pps: vec![h265_annexb(&ps::PPS)],
            vps: vec![h265_annexb(&ps::VPS)],
            width: None,
            height: None,
            framerate: Some(30.0),
            audio: None,
        };
        let init = Mp4SegmentMuxer::new().init_segment(&params).await.unwrap();
        let assembler = assembler_with_init(init).await;
        let master = assembler.master_playlist().await;
        // CODECS from the hvcC (Main, main tier, level 2.0, x265 constraint
        // byte 0x90); BANDWIDTH is the floored resolution estimate, not
        // halved for HEVC (stream/hls.md).
        assert!(
            master.contains("BANDWIDTH=500000,CODECS=\"hvc1.1.6.L60.90\""),
            "unexpected master playlist:\n{master}"
        );
    }

    #[tokio::test]
    async fn master_playlist_uses_hevc_fallback_for_unparsable_hvcc() {
        use crate::muxer::{Mp4SegmentMuxer, SegmentMuxer as _};
        // A garbage SPS produces an init whose sample entry is hvc1 but whose
        // hvcC carries the zeroed placeholder PTL: the stream is KNOWN to be
        // HEVC, so the pinned HEVC fallback constant is advertised —
        // never avc1, and never the "hvc1.0.0.L0" lie (stream/hls.md D7).
        let params = crate::frame::StreamParameters {
            video_codec: Some(crate::frame::VideoCodec::H265),
            sps: vec![h265_annexb(&[0x42, 0x01])],
            pps: vec![],
            vps: vec![],
            width: Some(1280),
            height: Some(720),
            framerate: None,
            audio: None,
        };
        let init = Mp4SegmentMuxer::new().init_segment(&params).await.unwrap();
        let assembler = assembler_with_init(init).await;
        let master = assembler.master_playlist().await;
        assert!(
            master.contains("CODECS=\"hvc1.1.6.L93.B0\""),
            "expected the pinned HEVC fallback:\n{master}"
        );
        assert!(!master.contains("avc1"), "must not advertise H.264");
    }

    #[tokio::test]
    async fn master_playlist_falls_back_to_h264_when_init_is_garbage() {
        // Unknown codec (unparsable init) must advertise the H.264 fallback,
        // never HEVC (stream/hls.md D7).
        let assembler = assembler_with_init(Bytes::from_static(b"not an mp4")).await;
        let master = assembler.master_playlist().await;
        assert!(
            master.contains("BANDWIDTH=2000000,CODECS=\"avc1.42001f\""),
            "unexpected master playlist:\n{master}"
        );
    }
}
