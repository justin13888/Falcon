//! Recorder: consumes frames from a single camera, cuts them into segments
//! on keyframe boundaries, hands segments to the muxer, encrypts (via the
//! [`Storage`] layer), uploads, persists, and emits `SegmentWritten` events.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use falcon_core::{
    BroadcastEventBus, CameraId, Event, EventBus, EventPayload, RecordingId, SegmentId,
    SegmentWrittenEvent,
};
use falcon_db::{Recording, RecordingRepo, RecordingStatus, Segment, SegmentRepo};
use falcon_storage::{ContentType, Storage, StorageKey};
use metrics::{counter, histogram};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, StreamParameters};
use crate::ingest::FrameStream;
use crate::motion::{MotionDecision, MotionGate};
use crate::muxer::SegmentMuxer;

/// Tunables that control how the recorder slices frames into segments.
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    pub camera_id: CameraId,
    /// Target segment length, measured in media time (PTS delta, not wall
    /// clock): we cut on the first keyframe once `frame.pts - first_pts`
    /// reaches this. See recording.md D2.
    pub target_segment_duration: Duration,
    /// Maximum segment length before we cut anyway, even without a keyframe.
    /// Acts as a safety net against bad ingest streams.
    pub max_segment_duration: Duration,
    /// Storage key prefix for this camera's segments. The recorder writes
    /// each segment under `{key_prefix}/recording-{rid}/seg-{seq:08}.m4s`
    /// (init at `{key_prefix}/recording-{rid}/init.m4s`); default below is
    /// `cameras/{camera_id}/segments`.
    pub key_prefix: String,
}

impl RecorderConfig {
    #[must_use]
    pub fn defaults_for_camera(camera_id: CameraId) -> Self {
        Self {
            camera_id,
            target_segment_duration: Duration::from_secs(2),
            max_segment_duration: Duration::from_secs(8),
            key_prefix: format!("cameras/{camera_id}/segments"),
        }
    }
}

/// Wraps the collaborators the recorder needs.
pub struct Recorder {
    config: RecorderConfig,
    storage: Arc<dyn Storage>,
    muxer: Arc<dyn SegmentMuxer>,
    motion: Arc<dyn MotionGate>,
    segments: Arc<dyn SegmentRepo>,
    recordings: Arc<dyn RecordingRepo>,
    event_bus: Arc<dyn EventBus>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("camera_id", &self.config.camera_id)
            .field("muxer", &self.muxer.name())
            .finish_non_exhaustive()
    }
}

impl Recorder {
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: RecorderConfig,
        storage: Arc<dyn Storage>,
        muxer: Arc<dyn SegmentMuxer>,
        motion: Arc<dyn MotionGate>,
        segments: Arc<dyn SegmentRepo>,
        recordings: Arc<dyn RecordingRepo>,
        event_bus: Arc<dyn EventBus>,
    ) -> Self {
        Self {
            config,
            storage,
            muxer,
            motion,
            segments,
            recordings,
            event_bus,
        }
    }

    /// Drive the recorder. Returns when the frame stream ends, the
    /// cancellation token is tripped, or a non-recoverable error occurs.
    /// Uses `params` for the codec / SPS / PPS the muxer needs.
    #[instrument(skip_all, fields(camera_id = %self.config.camera_id))]
    pub async fn run(
        &self,
        params: StreamParameters,
        mut frames: FrameStream,
        cancel: CancellationToken,
    ) -> Result<RecordingId, StreamError> {
        use futures::StreamExt as _;

        let started_at = Utc::now();
        let recording: Recording = self
            .recordings
            .start(self.config.camera_id, started_at)
            .await?;
        let recording_id = recording.id;
        info!(%recording_id, "recorder started");

        let init_segment = self.muxer.init_segment(&params).await?;
        if !init_segment.is_empty() {
            self.upload_init_segment(recording_id, init_segment).await?;
        }

        let mut buffer = SegmentBuffer::new(&self.config);
        let mut sequence: u64 = 0;

        let recording_result = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("cancellation requested; flushing");
                    break Ok::<_, StreamError>(());
                }
                next = frames.next() => match next {
                    None => {
                        info!("frame stream ended");
                        break Ok(());
                    }
                    Some(Err(err)) => {
                        error!(%err, "frame stream error");
                        break Err(err);
                    }
                    Some(Ok(frame)) => {
                        if !is_video(&frame) { continue; }
                        if matches!(self.motion.decide(&frame).await?, MotionDecision::Skip) {
                            counter!("falcon_recorder_frames_skipped_total",
                                "camera" => self.config.camera_id.to_string()).increment(1);
                            continue;
                        }
                        counter!("falcon_recorder_frames_recorded_total",
                            "camera" => self.config.camera_id.to_string()).increment(1);
                        if let Some(cut) = buffer.push(frame) {
                            self.emit_segment(recording_id, sequence, &params, cut).await?;
                            sequence = sequence.saturating_add(1);
                        }
                    }
                }
            }
        };

        // Flush remaining buffer if any.
        if let Some(final_cut) = buffer.drain() {
            if !final_cut.frames.is_empty() {
                if let Err(e) = self
                    .emit_segment(recording_id, sequence, &params, final_cut)
                    .await
                {
                    warn!(error = %e, "failed to flush final segment");
                }
            }
        }

        let (status, ended_at) = match &recording_result {
            Ok(()) => (RecordingStatus::Completed, Utc::now()),
            Err(_) => (RecordingStatus::Failed, Utc::now()),
        };
        if let Err(e) = self.recordings.end(recording_id, ended_at, status).await {
            warn!(error = %e, "failed to mark recording finished");
        }
        recording_result.map(|()| recording_id)
    }

    async fn upload_init_segment(
        &self,
        recording_id: RecordingId,
        body: Bytes,
    ) -> Result<(), StreamError> {
        let key_str = format!(
            "{prefix}/recording-{rid}/init.m4s",
            prefix = self.config.key_prefix,
            rid = recording_id
        );
        let key = StorageKey::new(key_str.clone()).map_err(StreamError::Storage)?;
        self.storage
            .put(&key, body, ContentType::new(self.muxer.content_type()))
            .await?;
        debug!(%key, "uploaded init segment");
        // Record the init key on the recording row so HLS resolves it from
        // the row instead of reconstructing it from a media segment key
        // (db/schema.md migration 0004, stream/hls.md init resolution).
        self.recordings.set_init_key(recording_id, &key_str).await?;
        Ok(())
    }

    async fn emit_segment(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        params: &StreamParameters,
        cut: SegmentCut,
    ) -> Result<(), StreamError> {
        let body = self
            .muxer
            .build_segment(params, &cut.frames, cut.duration)
            .await?;
        let bytes_len = body.len();
        let segment_id = SegmentId::new();
        let key_str = format!(
            "{prefix}/recording-{rid}/seg-{seq:08}.m4s",
            prefix = self.config.key_prefix,
            rid = recording_id,
            seq = sequence
        );
        let key = StorageKey::new(key_str.clone()).map_err(StreamError::Storage)?;
        let started = std::time::Instant::now();
        self.storage
            .put(&key, body, ContentType::new(self.muxer.content_type()))
            .await?;
        let upload_seconds = started.elapsed().as_secs_f64();
        histogram!("falcon_recorder_segment_upload_seconds",
            "muxer" => self.muxer.name())
        .record(upload_seconds);

        let segment = Segment {
            id: segment_id,
            recording_id,
            camera_id: self.config.camera_id,
            sequence,
            started_at: cut.started_at,
            duration_seconds: cut.duration.as_secs_f64(),
            size_bytes: bytes_len as u64,
            storage_key: key_str.clone(),
            content_type: self.muxer.content_type().to_string(),
            is_keyframe_aligned: cut.starts_on_keyframe,
        };
        self.segments.insert(&segment).await?;

        self.event_bus
            .publish(Event::new(EventPayload::SegmentWritten(
                SegmentWrittenEvent {
                    camera_id: self.config.camera_id,
                    recording_id,
                    segment_id,
                    sequence,
                    duration_seconds: cut.duration.as_secs_f64(),
                    size_bytes: bytes_len as u64,
                    storage_key: key_str,
                },
            )));

        counter!("falcon_recorder_segments_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        debug!(
            camera_id = %self.config.camera_id,
            %segment_id,
            sequence,
            bytes = bytes_len,
            "segment written"
        );
        Ok(())
    }
}

fn is_video(frame: &MediaFrame) -> bool {
    matches!(frame.kind, FrameKind::Video(_))
}

// ---------------------------------------------------------------------------
// SegmentBuffer
// ---------------------------------------------------------------------------

/// Result of pushing a frame: a finalized segment, or `None` if buffering.
struct SegmentBuffer<'a> {
    cfg: &'a RecorderConfig,
    frames: Vec<MediaFrame>,
    started_at: Option<DateTime<Utc>>,
    started_on_keyframe: bool,
    first_pts: Option<Duration>,
}

struct SegmentCut {
    frames: Vec<MediaFrame>,
    duration: Duration,
    started_at: DateTime<Utc>,
    starts_on_keyframe: bool,
}

impl<'a> SegmentBuffer<'a> {
    fn new(cfg: &'a RecorderConfig) -> Self {
        Self {
            cfg,
            frames: Vec::with_capacity(120),
            started_at: None,
            started_on_keyframe: false,
            first_pts: None,
        }
    }

    fn push(&mut self, frame: MediaFrame) -> Option<SegmentCut> {
        if self.frames.is_empty() {
            self.started_at = Some(frame.received_at);
            self.started_on_keyframe = frame.is_keyframe;
            self.first_pts = Some(frame.pts);
        }

        // The cut decision: we want to cut on a keyframe BOUNDARY, so we
        // cut BEFORE adding the keyframe if the buffer has reached target.
        let elapsed = self
            .first_pts
            .map(|first| frame.pts.saturating_sub(first))
            .unwrap_or_default();

        if !self.frames.is_empty()
            && elapsed >= self.cfg.target_segment_duration
            && frame.is_keyframe
        {
            let mut frames_out = std::mem::take(&mut self.frames);
            let started_at = self.started_at.unwrap_or_else(Utc::now);
            let starts_on_keyframe = self.started_on_keyframe;
            let duration = elapsed;
            // Re-seed buffer with current keyframe so the next segment begins on it.
            self.started_at = Some(frame.received_at);
            self.started_on_keyframe = true;
            self.first_pts = Some(frame.pts);
            self.frames.push(frame);
            return Some(SegmentCut {
                frames: {
                    frames_out.shrink_to_fit();
                    frames_out
                },
                duration,
                started_at,
                starts_on_keyframe,
            });
        }

        // Safety: also cut if max duration exceeded, even without a keyframe.
        if !self.frames.is_empty() && elapsed >= self.cfg.max_segment_duration {
            warn!(
                "cutting segment without keyframe after {:.1}s",
                elapsed.as_secs_f32()
            );
            let frames_out = std::mem::take(&mut self.frames);
            let started_at = self.started_at.take().unwrap_or_else(Utc::now);
            let starts_on_keyframe = self.started_on_keyframe;
            let duration = elapsed;
            self.started_on_keyframe = frame.is_keyframe;
            self.started_at = Some(frame.received_at);
            self.first_pts = Some(frame.pts);
            self.frames.push(frame);
            return Some(SegmentCut {
                frames: frames_out,
                duration,
                started_at,
                starts_on_keyframe,
            });
        }

        self.frames.push(frame);
        None
    }

    fn drain(&mut self) -> Option<SegmentCut> {
        if self.frames.is_empty() {
            return None;
        }
        let frames = std::mem::take(&mut self.frames);
        let started_at = self.started_at.take().unwrap_or_else(Utc::now);
        let starts_on_keyframe = self.started_on_keyframe;
        let last_pts = frames.last().map(|f| f.pts).unwrap_or_default();
        let duration = self
            .first_pts
            .take()
            .map(|first| last_pts.saturating_sub(first))
            .unwrap_or_default();
        Some(SegmentCut {
            frames,
            duration,
            started_at,
            starts_on_keyframe,
        })
    }
}

// ---------------------------------------------------------------------------
// Convenience constructors used by tests.
// ---------------------------------------------------------------------------

impl Recorder {
    #[doc(hidden)]
    pub fn shared_test_bus() -> Arc<dyn EventBus> {
        Arc::new(BroadcastEventBus::new(64))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use falcon_core::BroadcastEventBus;
    use falcon_db::{CameraRepo, Pool, SqlxCameraRepo, SqlxRecordingRepo, SqlxSegmentRepo};
    use falcon_storage::OpendalStorage;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::frame::VideoCodec;
    use crate::ingest::{CameraIngest, SyntheticCameraIngest};
    use crate::motion::AlwaysRecord;
    use crate::muxer::ConcatSegmentMuxer;

    async fn setup(camera_id: CameraId) -> (Pool, Arc<dyn Storage>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cam = falcon_db::Camera {
            id: camera_id,
            name: "c".into(),
            url: "synthetic://".into(),
            transport: "tcp".into(),
            state: falcon_core::CameraState::Healthy,
            state_detail: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        cams.create(&cam).await.unwrap();
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        (pool, storage)
    }

    #[tokio::test]
    async fn synthetic_pipeline_writes_segments() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(60),
            max_segment_duration: Duration::from_millis(200),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let muxer: Arc<dyn SegmentMuxer> = Arc::new(ConcatSegmentMuxer);
        let motion: Arc<dyn MotionGate> = Arc::new(AlwaysRecord);
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(32));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            muxer.clone(),
            motion,
            segments.clone(),
            recordings,
            bus,
        );

        // Synthetic: 60 frames, keyframe every 10 (i.e. every ~10ms at 1ms interval).
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(10)
            .with_total_frames(120);
        let (params, stream) = ingest.start().await.unwrap();
        assert!(matches!(params.video_codec, Some(VideoCodec::H264)));

        let cancel = CancellationToken::new();
        let rid = recorder.run(params, stream, cancel).await.unwrap();
        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        assert!(!segs.is_empty(), "should have written at least one segment");
        for s in &segs {
            // Each segment should be non-empty in the storage backend.
            let got = storage
                .get(&StorageKey::new(s.storage_key.clone()).unwrap())
                .await
                .unwrap();
            assert!(!got.is_empty());
        }
    }

    #[tokio::test]
    async fn cancellation_returns_promptly() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let cfg = RecorderConfig::defaults_for_camera(camera_id);
        let muxer: Arc<dyn SegmentMuxer> = Arc::new(ConcatSegmentMuxer);
        let motion: Arc<dyn MotionGate> = Arc::new(AlwaysRecord);
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(32));
        let recorder = Recorder::new(cfg, storage, muxer, motion, segments, recordings, bus);
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(5))
            .with_total_frames(10_000);
        let (params, stream) = ingest.start().await.unwrap();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_clone.cancel();
        });
        let _ = recorder.run(params, stream, cancel).await.unwrap();
    }
}
