//! Recordings: rolled over when the stream changes, and their init segments.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::RecordingId;
use falcon_db::RecordingStatus;
use falcon_media::{MediaFrame, ParameterSets, SegmentCutter, StreamParameters};
use falcon_storage::{ContentType, StorageKey};
use jiff::Timestamp;
use metrics::counter;
use tracing::{debug, info, warn};

use super::Recorder;
use crate::error::RecordError;

/// Take in-band parameter sets as the stream's. The size is cleared, so that
/// the muxer derives it from the new SPS.
pub(super) fn adopt(params: &mut StreamParameters, sets: ParameterSets) {
    params.vps = sets.vps;
    params.sps = sets.sps;
    params.pps = sets.pps;
    params.width = None;
    params.height = None;
}

impl Recorder {
    /// Finalize the current recording and start a fresh one with the new codec
    /// configuration: drain + emit the buffered segment (audio partitioned at
    /// the changed keyframe's PTS, exactly like a normal cut — audio at or
    /// past the boundary belongs to the NEW recording's first segment, never
    /// the old recording's final one), end the recording `Completed`, adopt
    /// the in-band parameter sets (SPS/PPS, plus VPS on H.265; clearing
    /// width/height so the muxer re-derives them from the new SPS), start a
    /// new recording, rebuild + upload its init segment, and restart the
    /// segment sequence. The RTSP session is never touched — only the
    /// recording rolls.
    ///
    /// `recording_ended` tracks the window between ending the old recording
    /// and starting its successor: a failure inside it must not let
    /// [`Recorder::run`]'s finalization re-end the old row (its `Completed`
    /// would be overwritten `Failed`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn rollover_recording(
        &self,
        recording_id: &mut RecordingId,
        sequence: &mut u64,
        recording_ended: &mut bool,
        params: &mut StreamParameters,
        buffer: &mut SegmentCutter,
        sets: ParameterSets,
        boundary_pts: Duration,
    ) -> Result<(), RecordError> {
        if let Some(cut) = buffer.drain_before(boundary_pts)
            && !cut.frames.is_empty()
        {
            self.write_segment(*recording_id, *sequence, params, cut)
                .await?;
        }
        // A chunk never spans recordings: the old one's tail is uploaded
        // before the recording is ended.
        self.storage_took(self.chunk.seal().await?);
        self.recordings
            .end(*recording_id, Timestamp::now(), RecordingStatus::Completed)
            .await?;
        *recording_ended = true;

        adopt(params, sets);

        let recording = self
            .recordings
            .start(self.config.camera_id, Timestamp::now())
            .await?;
        let previous = *recording_id;
        *recording_id = recording.id;
        // Rollover starts a new recording: republish so events analyzed
        // after the boundary name the successor, not the completed row.
        self.open_cursor(*recording_id);
        *recording_ended = false;
        *sequence = 0;
        self.store_init_segment(*recording_id, params).await?;
        counter!("falcon_recorder_param_rollovers_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        info!(
            previous_recording = %previous,
            new_recording = %recording_id,
            "stream parameters changed mid-stream; rolled over to a new recording"
        );
        Ok(())
    }

    /// Mark the footage from `late`, a PTS analysis confirmed motion at
    /// after the gate had answered without it (adr/0066): the part and
    /// segment being cut, the open chunk, and the sealed chunks awaiting
    /// their tier that end after it. The PTS maps to wall time through
    /// `frame`, the frame being recorded. A failed database mark is logged
    /// and the recording goes on: the gate marks the frames that follow.
    pub(super) async fn mark_late_motion(
        &self,
        frame: &MediaFrame,
        late: Duration,
        buffer: &mut SegmentCutter,
    ) {
        let behind = jiff::SignedDuration::try_from(frame.pts.saturating_sub(late))
            .unwrap_or(jiff::SignedDuration::ZERO);
        let from = frame
            .received_at
            .checked_sub(behind)
            .unwrap_or(frame.received_at);
        buffer.mark_motion();
        counter!("falcon_recorder_late_motion_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        match self.chunk.mark_motion_after(from).await {
            Ok(marked) => debug!(%from, marked, "marked motion analysis reported late"),
            Err(e) => warn!(error = %e, %from, "failed to mark late motion on sealed chunks"),
        }
    }

    /// Build and store the init segment of a recording with no segments yet,
    /// replacing one it already has. Building it also resets the muxer's
    /// fragment numbering.
    pub(super) async fn store_init_segment(
        &self,
        recording_id: RecordingId,
        params: &StreamParameters,
    ) -> Result<(), RecordError> {
        let init_segment = self.muxer.init_segment(params).await?;
        if init_segment.is_empty() {
            return Ok(());
        }
        self.upload_init_segment(recording_id, init_segment).await
    }

    async fn upload_init_segment(
        &self,
        recording_id: RecordingId,
        body: Bytes,
    ) -> Result<(), RecordError> {
        let key_str = format!(
            "{prefix}/recording-{rid}/init.m4s",
            prefix = self.config.key_prefix,
            rid = recording_id
        );
        let key = StorageKey::new(key_str.clone()).map_err(RecordError::Storage)?;
        self.media
            .put_object(
                &key,
                self.config.camera_id,
                body,
                ContentType::new(self.muxer.content_type()),
            )
            .await?;
        debug!(%key, "uploaded init segment");
        // Record the init key on the recording row so HLS resolves it from the
        // row instead of reconstructing it from a media segment key.
        self.recordings.set_init_key(recording_id, &key_str).await?;
        Ok(())
    }
}
