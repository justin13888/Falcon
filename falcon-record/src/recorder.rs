//! Recorder: consumes frames from a single camera, cuts them into segments
//! on keyframe boundaries, hands segments to the muxer, appends each to the
//! camera's open chunk (sealed per fragment when encryption is on, uploaded
//! whole once full, adr/0036), indexes it, and emits `SegmentWritten`
//! events.
//!
//! Every frame from a session's first keyframe on (adr/0090) is recorded
//! whatever the camera's recording mode: the motion gate's verdict only marks
//! the chunk holding the frame as having motion, and retention keeps or
//! discards the chunk on that mark later (adr/0066).

mod config;
mod opening;
mod recording;
mod segment;

use std::sync::Arc;

use falcon_core::{CameraMeter, EventBus, HealthSignal, RecordingCursors, RecordingId, SegmentId};
use falcon_db::{ChunkRepo, Recording, RecordingRepo, RecordingStatus, SegmentRepo};
use falcon_storage::ChunkStore;
use jiff::Timestamp;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, warn};

use crate::chunking::ChunkWriter;
use crate::error::RecordError;
use falcon_ingest::FrameStream;
use falcon_media::SegmentCutter;
use falcon_media::SegmentMuxer;
use falcon_media::{FrameKind, StreamParameters};
use falcon_media::{MotionDecision, MotionGate};

pub use config::RecorderConfig;
use opening::{Judged, Opening};

/// Wraps the collaborators the recorder needs.
pub struct Recorder {
    config: RecorderConfig,
    media: Arc<ChunkStore>,
    chunk: ChunkWriter,
    muxer: Arc<dyn SegmentMuxer>,
    motion: Arc<dyn MotionGate>,
    segments: Arc<dyn SegmentRepo>,
    recordings: Arc<dyn RecordingRepo>,
    event_bus: Arc<dyn EventBus>,
    /// Where this camera's recording currently is, published for the analysis
    /// path so detection/face/audio events can name their footage. `None`
    /// leaves every event unlinked, which is legal everywhere.
    cursors: Option<RecordingCursors>,
    /// Told of every segment indexed, so gaps between them are counted
    /// (adr/0067).
    meter: Option<Arc<CameraMeter>>,
    /// The `storage:writes` component, one cause per camera (adr/0072).
    storage_health: Option<Arc<HealthSignal>>,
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
        media: Arc<ChunkStore>,
        muxer: Arc<dyn SegmentMuxer>,
        motion: Arc<dyn MotionGate>,
        segments: Arc<dyn SegmentRepo>,
        chunks: Arc<dyn ChunkRepo>,
        recordings: Arc<dyn RecordingRepo>,
        event_bus: Arc<dyn EventBus>,
    ) -> Self {
        let chunk = ChunkWriter::new(
            config.camera_id,
            config.key_prefix.clone(),
            config.chunk_duration,
            media.clone(),
            chunks,
        );
        Self {
            config,
            media,
            chunk,
            muxer,
            motion,
            segments,
            recordings,
            event_bus,
            cursors: None,
            meter: None,
            storage_health: None,
        }
    }

    /// Publish this recorder's position to the shared cursor map, so the
    /// analysis path can attribute its events to the footage being written.
    ///
    /// Opt-in rather than a constructor argument: `Recorder::new` already
    /// carries seven dependencies, and every existing caller -- tests
    /// included -- stays correct without linkage, which is exactly the
    /// property that makes linkage an enrichment instead of a coupling.
    #[must_use]
    pub fn with_cursors(mut self, cursors: RecordingCursors) -> Self {
        self.cursors = Some(cursors);
        self
    }

    /// Report the footage recorded to this camera's meter (adr/0067).
    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Degrade `health`, which every camera's recorder shares, while a store
    /// fails this one's writes (adr/0072).
    #[must_use]
    pub fn with_storage_health(mut self, health: Arc<HealthSignal>) -> Self {
        self.storage_health = Some(health);
        self
    }

    /// Announce a recording and pre-allocate its first segment id.
    fn open_cursor(&self, recording_id: RecordingId) {
        if let Some(cursors) = &self.cursors {
            cursors.open(self.config.camera_id, recording_id, SegmentId::new());
        }
    }

    /// Stop publishing a position. Events analyzed after this are honestly
    /// unlinked rather than attributed to footage no longer being written.
    fn close_cursor(&self) {
        if let Some(cursors) = &self.cursors {
            cursors.close(self.config.camera_id);
        }
    }

    /// Drive the recorder. Returns when the frame stream ends, the
    /// cancellation token is tripped, or a non-recoverable error occurs.
    /// Uses `params` for the codec / SPS / PPS the muxer needs.
    #[instrument(skip_all, fields(camera_id = %self.config.camera_id))]
    pub async fn run(
        &self,
        params: StreamParameters,
        frames: FrameStream,
        cancel: CancellationToken,
    ) -> Result<RecordingId, RecordError> {
        let mut params = params;
        let mut frames = frames;
        let started_at = Timestamp::now();
        let recording: Recording = self
            .recordings
            .start(self.config.camera_id, started_at)
            .await?;
        let mut recording_id = recording.id;
        self.open_cursor(recording_id);
        info!(%recording_id, "recorder started");

        let mut buffer = SegmentCutter::new(self.config.cuts());
        let mut opening = Opening::new(self.config.max_segment_duration);
        let mut sequence: u64 = 0;
        // Whether the row `recording_id` names has ALREADY been ended: true
        // only in the window where a rollover completed the old recording
        // but failed before starting its successor. The finalization below
        // must not re-end that row — it would overwrite its honest
        // `Completed` status with `Failed`.
        let mut recording_ended = false;

        // Everything after `RecordingRepo::start` funnels through this one
        // result so that EVERY exit path — clean stream end, cancellation,
        // stream error, motion-gate error, muxer/storage/DB failure, rollover
        // failure — reaches the finalization below (flush best-effort +
        // `RecordingRepo::end`). A recording leaked
        // `active` would claim the camera is recording forever, and its last
        // chunk would wait for the chunk sweep.
        let recording_result = self
            .record_frames(
                &mut recording_id,
                &mut sequence,
                &mut recording_ended,
                &mut params,
                &mut opening,
                &mut buffer,
                &mut frames,
                &cancel,
            )
            .await;

        // A session that ended while it waited for a keyframe is recorded
        // with what it held. No init segment, no recording: that fails it.
        let held = opening.finish();
        let recording_result = match self
            .record_all(
                recording_id,
                &mut sequence,
                &params,
                &mut opening,
                &mut buffer,
                held,
            )
            .await
        {
            Ok(()) => recording_result,
            Err(e) => {
                warn!(error = %e, "failed to record what the session held");
                self.storage_failed(&e);
                recording_result.and(Err(e))
            }
        };

        // Flush what is still buffered (best-effort).
        let mut flushed = true;
        if let Err(e) = self
            .flush(recording_id, sequence, &params, &mut buffer)
            .await
        {
            warn!(error = %e, "failed to flush final segment");
            self.storage_failed(&e);
            flushed = false;
        }

        // Seal the open chunk, uploading the recording's tail. A failure
        // fails the recording; the chunk stays open in the database and the
        // spool, and boot recovery uploads it.
        let recording_result = match self.chunk.seal().await {
            Ok(sealed) => {
                self.storage_took(sealed && flushed && recording_result.is_ok());
                recording_result
            }
            Err(e) => {
                warn!(error = %e, "failed to seal the final chunk; boot recovery will");
                recording_result.and(Err(e))
            }
        };

        if let Err(e) = &recording_result {
            self.storage_failed(e);
        }

        // A rollover that ended the old recording `Completed` but failed
        // before a successor row existed leaves nothing active to finalize:
        // re-ending here would overwrite the honest `Completed` with
        // `Failed`.
        if !recording_ended {
            let (status, ended_at) = match &recording_result {
                Ok(()) => (RecordingStatus::Completed, Timestamp::now()),
                Err(_) => (RecordingStatus::Failed, Timestamp::now()),
            };
            if let Err(e) = self.recordings.end(recording_id, ended_at, status).await {
                warn!(error = %e, "failed to mark recording finished");
            }
        }
        // Unconditional: whether the recording ended cleanly, failed, or was
        // already closed by a half-finished rollover, this camera is no
        // longer writing footage and must stop being reported as if it were.
        self.close_cursor();
        recording_result.map(|()| recording_id)
    }

    /// Drive the frame loop for one session.
    /// Any `Err` returned here flows back into [`Recorder::run`]'s
    /// finalization (final flush + `RecordingRepo::end` as `Failed`), so no
    /// failure mode can leak a recording row stuck `active`.
    #[allow(clippy::too_many_arguments)]
    async fn record_frames(
        &self,
        recording_id: &mut RecordingId,
        sequence: &mut u64,
        recording_ended: &mut bool,
        params: &mut StreamParameters,
        opening: &mut Opening,
        buffer: &mut SegmentCutter,
        frames: &mut FrameStream,
        cancel: &CancellationToken,
    ) -> Result<(), RecordError> {
        use futures::StreamExt as _;

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    info!("cancellation requested; flushing");
                    return Ok(());
                }
                next = frames.next() => match next {
                    None => {
                        info!("frame stream ended");
                        return Ok(());
                    }
                    Some(Err(err)) => {
                        error!(%err, "frame stream error");
                        return Err(err.into());
                    }
                    Some(Ok(frame)) => {
                        // Audio frames ride alongside video into the same
                        // segments: they are never gated, never counted as
                        // recorded video frames, and never consulted for a
                        // cut.
                        if matches!(frame.kind, FrameKind::Audio(_)) {
                            let judged = opening.admit(frame, false);
                            self.record_all(
                                *recording_id,
                                sequence,
                                params,
                                opening,
                                buffer,
                                judged,
                            )
                            .await?;
                            continue;
                        }
                        // Past the audio branch every frame is video —
                        // `FrameKind` has exactly the two variants. Mid-stream
                        // codec-configuration change (new in-band parameter
                        // sets — SPS/PPS, plus VPS on H.265 — that byte-differ
                        // from the current ones): roll over to a fresh
                        // recording so the one-init-per-recording model stays
                        // true and playback keeps working. At the keyframe a
                        // recording starts at, nothing is stored under the old
                        // sets yet: it takes the new ones itself (adr/0090).
                        if frame.is_keyframe
                            && let FrameKind::Video(codec) = frame.kind
                        {
                            let starts_here = opening.reach_keyframe(frame.pts);
                            if let Some(sets) = falcon_media::nal::extract_inband_parameter_sets(
                                codec,
                                &frame.payload,
                            ) && !params.codec_config_eq(&sets)
                            {
                                if starts_here {
                                    recording::adopt(params, sets);
                                } else {
                                    self.rollover_recording(
                                        recording_id,
                                        sequence,
                                        recording_ended,
                                        params,
                                        buffer,
                                        sets,
                                        frame.pts,
                                    )
                                    .await?;
                                }
                            }
                        }
                        // The verdict marks the frame's chunk; it never
                        // drops the frame (adr/0066). The gate answers
                        // without waiting on analysis.
                        let motion =
                            matches!(self.motion.decide(&frame).await?, MotionDecision::Record);
                        if let Some(late) = self.motion.take_late_motion() {
                            self.mark_late_motion(&frame, late, buffer)
                                .await;
                        }
                        let judged = opening.admit(frame, motion);
                        self.record_all(
                            *recording_id,
                            sequence,
                            params,
                            opening,
                            buffer,
                            judged,
                        )
                        .await?;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests;
