//! Recorded footage over HLS: a time range as a VOD playlist, and the
//! segments and init segments it names (stream/hls.md "Time-range VOD
//! playlists").

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::{CameraId, RecordingId};
use falcon_db::{RecordingRepo, Segment, SegmentRepo, SegmentWindow};
use falcon_storage::{ChunkStore, FragmentRange, StorageKey};
use jiff::Timestamp;

use crate::cache::FragmentCache;
use crate::error::LiveError;

/// Cap on the VOD generator's segment-row query (stream/hls.md). Six hours at
/// the fastest plausible segment cadence (~0.33 s) still fits; this is a
/// defense against a pathological duration config, not a pagination surface.
const VOD_SEGMENT_LIMIT: u32 = 65_536;

/// One camera's recorded footage.
#[derive(Clone)]
pub struct RecordedHls {
    camera_id: CameraId,
    media: Arc<ChunkStore>,
    segments_repo: Arc<dyn SegmentRepo>,
    recordings_repo: Arc<dyn RecordingRepo>,
    cache: Arc<FragmentCache>,
}

impl std::fmt::Debug for RecordedHls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordedHls")
            .field("camera_id", &self.camera_id)
            .finish_non_exhaustive()
    }
}

impl RecordedHls {
    /// `cache` may be shared by every camera.
    #[must_use]
    pub fn new(
        camera_id: CameraId,
        media: Arc<ChunkStore>,
        segments_repo: Arc<dyn SegmentRepo>,
        recordings_repo: Arc<dyn RecordingRepo>,
        cache: Arc<FragmentCache>,
    ) -> Self {
        Self {
            camera_id,
            media,
            segments_repo,
            recordings_repo,
            cache,
        }
    }

    /// Render the time-range VOD playlist for `[start, end)` — historical
    /// playback (stream/hls.md "Time-range VOD playlists", D6): the range's
    /// segment rows in media order, with a discontinuity and a fresh
    /// `#EXT-X-MAP` at every recording switch.
    pub async fn vod_playlist(
        &self,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<String, LiveError> {
        let mut entries = self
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
        // Media order: recording ids are UUIDv7 (time-sortable) and sequences
        // restart at 0 per recording.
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
        render_segments(&mut out, &entries);
        out.push_str("#EXT-X-ENDLIST\n");
        Ok(out)
    }

    /// Fetch the bytes for the segment identified by the exact
    /// `(recording_id, sequence)` pair (stream/hls.md D8 — per-recording
    /// sequences restart at 0, so a bare sequence does not name a segment).
    ///
    /// A segment is one fragment of a chunk (adr/0008), so its bytes are a
    /// byte range of the chunk that only its index row knows, and every
    /// fetch reads that row first: it says whose camera the fragment is and
    /// that retention still keeps it. The bytes then come from the cache of
    /// decrypted fragments, or are read from the spool while the chunk is
    /// open, and with a ranged read once it is sealed.
    pub async fn segment_bytes(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Bytes>, LiveError> {
        let Some((key, range)) = self.find_in_db(recording_id, sequence).await? else {
            return Ok(None);
        };
        if let Some(bytes) = self.cache.get(recording_id, sequence) {
            return Ok(Some(bytes));
        }
        let key = StorageKey::new(key).map_err(LiveError::Storage)?;
        match self.media.read_fragment(&key, self.camera_id, range).await {
            Ok(b) => {
                self.cache.insert(recording_id, sequence, b.clone());
                Ok(Some(b))
            }
            // Retention deleted the chunk between the row read and the
            // byte read.
            Err(falcon_storage::StorageError::NotFound { .. }) => Ok(None),
            Err(e) => Err(LiveError::Storage(e)),
        }
    }

    async fn find_in_db(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<(String, FragmentRange)>, LiveError> {
        // Point read on the unique (recording_id, sequence) index — bounded
        // query cost at any playback depth, so VOD seeks arbitrarily far back
        // resolve without a window-style scan cap (stream/hls.md D3, D6).
        Ok(self
            .segments_repo
            .get_by_recording_and_sequence(recording_id, sequence)
            .await?
            .filter(|s| s.camera_id == self.camera_id)
            .map(|s| {
                let range = FragmentRange {
                    offset: s.byte_offset,
                    len: s.size_bytes,
                };
                (s.storage_key, range)
            }))
    }

    /// The storage key of a recording's init segment: the recording row's
    /// `init_storage_key`. An unknown recording, or another camera's, has
    /// none.
    async fn init_key_for(&self, rid: RecordingId) -> Result<Option<String>, LiveError> {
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

        // Rows older than migration 0004 name no init key. It is beside the
        // recording's segments, so the prefix comes from one of them, and
        // never from another recording's: that is another decoder
        // configuration (stream/hls.md init resolution).
        let first = self.segments_repo.list_for_recording(rid, 1, 0).await?;
        Ok(first
            .first()
            .and_then(|seg| seg.storage_key.rsplit_once("/seg-"))
            .map(|(prefix, _)| format!("{prefix}/init.m4s")))
    }

    /// Init bytes for a specific recording — served for
    /// `init.m4s?rec=<id>`, the MAP a playlist emits per recording.
    pub async fn init_bytes_for(&self, rid: RecordingId) -> Result<Option<Bytes>, LiveError> {
        let Some(key_str) = self.init_key_for(rid).await? else {
            return Ok(None);
        };
        let key = StorageKey::new(key_str).map_err(LiveError::Storage)?;
        match self.media.get_object(&key, self.camera_id).await {
            Ok(b) => Ok(Some(b)),
            Err(falcon_storage::StorageError::NotFound { .. }) => Ok(None),
            Err(e) => Err(LiveError::Storage(e)),
        }
    }
}

fn render_segments(out: &mut String, segments: &[Segment]) {
    let mut previous: Option<RecordingId> = None;
    for segment in segments {
        let rec = segment.recording_id;
        if previous != Some(rec) {
            if previous.is_some() {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            out.push_str(&format!("#EXT-X-MAP:URI=\"init.m4s?rec={rec}\"\n"));
            previous = Some(rec);
        }
        // Sequences restart at 0 per recording, so the URI must carry the
        // recording to be unambiguous across a switch (stream/hls.md D8).
        out.push_str(&format!(
            "#EXTINF:{:.3},\nsegments/{}.m4s?rec={rec}\n",
            segment.duration_seconds, segment.sequence
        ));
    }
}

#[cfg(test)]
mod tests;
