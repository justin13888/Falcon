//! Recordings: rolled over when the stream changes, and their init segments.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::RecordingId;
use falcon_db::RecordingStatus;
use falcon_media::{MediaFrame, ParameterSets, SegmentCutter, StreamParameters};
use falcon_storage::{ContentType, RecordingClaim, StorageKey};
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

/// The recording being made.
pub(super) struct Current {
    pub(super) id: RecordingId,
    /// Whether its row has already been ended: only between a rollover
    /// completing the old recording and starting its successor. Ending it
    /// again would overwrite its honest `Completed` with `Failed`.
    pub(super) ended: bool,
    /// Tells this process's sweep it is alive. Dropped after the row was
    /// ended or, by a panic, instead: the sweep then ends it.
    _claim: RecordingClaim,
}

impl Recorder {
    /// Start a recording, claimed before its row can be seen (adr/0092),
    /// and announce it.
    pub(super) async fn start_recording(&self) -> Result<Current, RecordError> {
        let id = RecordingId::new();
        let claim = self.media.claim_recording(id);
        let recording = self
            .recordings
            .start_as(id, self.config.camera_id, Timestamp::now())
            .await?;
        self.open_cursor(recording.id);
        Ok(Current {
            id: recording.id,
            ended: false,
            _claim: claim,
        })
    }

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
    /// A failure to start the successor leaves `current` the old recording,
    /// ended.
    pub(super) async fn rollover_recording(
        &self,
        current: &mut Current,
        sequence: &mut u64,
        params: &mut StreamParameters,
        buffer: &mut SegmentCutter,
        sets: ParameterSets,
        boundary_pts: Duration,
    ) -> Result<(), RecordError> {
        if let Some(cut) = buffer.drain_before(boundary_pts)
            && !cut.frames.is_empty()
        {
            self.write_segment(current.id, *sequence, params, cut)
                .await?;
        }
        // A chunk never spans recordings: the old one's tail is uploaded
        // before the recording is ended.
        self.storage_took(self.chunk.seal().await?);
        self.recordings
            .end(current.id, Timestamp::now(), RecordingStatus::Completed)
            .await?;
        current.ended = true;

        adopt(params, sets);

        let previous = current.id;
        // Announces the successor too, so events analyzed after the boundary
        // name it, not the completed row.
        *current = self.start_recording().await?;
        *sequence = 0;
        self.store_init_segment(current.id, params).await?;
        counter!("falcon_recorder_param_rollovers_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        info!(
            previous_recording = %previous,
            new_recording = %current.id,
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

    /// Build and store a recording's init segment, once and before its first
    /// segment. Building it also resets the muxer's fragment numbering.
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
