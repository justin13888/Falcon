//! Storing and indexing one segment.

use falcon_core::{Event, EventPayload, RecordingId, SegmentId, SegmentWrittenEvent};
use falcon_db::Segment;
use falcon_media::{FrameKind, PartCut, SegmentCutter, StreamParameters};
use metrics::{counter, histogram};
use tracing::debug;

use super::{Judged, Opening, Recorder};
use crate::error::RecordError;

impl Recorder {
    /// A recording ended on `error`. Only a store's failure is told of: the
    /// supervisor tells of the others.
    pub(super) fn storage_failed(&self, error: &RecordError) {
        if let (Some(health), RecordError::Storage(_)) = (&self.storage_health, error) {
            // Every viewer reads it, so it names neither camera nor key.
            health.degrade_cause(
                self.config.camera_id.to_string(),
                "footage could not be written to storage; the log says why",
            );
        }
    }

    /// A whole chunk went through the spool and into the store. Nothing
    /// less shows that writes work again: a store can take the init segment
    /// and be full before the first chunk.
    pub(super) fn storage_took(&self, sealed: bool) {
        if let (Some(health), true) = (&self.storage_health, sealed) {
            health.recover_cause(
                self.config.camera_id.to_string(),
                "footage is written to storage again",
            );
        }
    }

    /// The id to write the segment being cut under, advancing the published
    /// position to the segment that starts accumulating now. Without a
    /// cursor this is just a fresh id, which is what the recorder did
    /// before.
    fn next_segment_id(&self, recording_id: RecordingId) -> SegmentId {
        let fresh = SegmentId::new();
        self.cursors.as_ref().map_or(fresh, |cursors| {
            cursors.advance(self.config.camera_id, recording_id, fresh)
        })
    }

    /// Record what `opening` let through. The first of it starts the
    /// session's recording, whose init segment is stored then and not
    /// before: until then the first keyframe can still change it, and an
    /// init segment written twice can be read back as it first was
    /// (adr/0090).
    pub(super) async fn record_all(
        &self,
        recording_id: RecordingId,
        sequence: &mut u64,
        params: &StreamParameters,
        opening: &mut Opening,
        buffer: &mut SegmentCutter,
        judged: Vec<Judged>,
    ) -> Result<(), RecordError> {
        if !judged.is_empty() && opening.begin() {
            self.store_init_segment(recording_id, params).await?;
        }
        for judged in judged {
            self.record(recording_id, sequence, params, buffer, judged)
                .await?;
        }
        Ok(())
    }

    /// Record one frame, writing the segment it ends if it ends one.
    async fn record(
        &self,
        recording_id: RecordingId,
        sequence: &mut u64,
        params: &StreamParameters,
        buffer: &mut SegmentCutter,
        Judged { frame, motion }: Judged,
    ) -> Result<(), RecordError> {
        if matches!(frame.kind, FrameKind::Audio(_)) {
            buffer.push_audio(frame);
            return Ok(());
        }
        if !motion {
            counter!("falcon_recorder_frames_without_motion_total",
                "camera" => self.config.camera_id.to_string())
            .increment(1);
        }
        counter!("falcon_recorder_frames_recorded_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        if let Some(cut) = buffer.push(frame, motion) {
            self.write_segment(recording_id, *sequence, params, cut)
                .await?;
            *sequence = sequence.saturating_add(1);
        }
        Ok(())
    }

    /// Record the segment the session's end left open.
    pub(super) async fn flush(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        params: &StreamParameters,
        buffer: &mut SegmentCutter,
    ) -> Result<(), RecordError> {
        match buffer.drain() {
            Some(cut) if !cut.frames.is_empty() => {
                self.write_segment(recording_id, sequence, params, cut)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// Mux one segment, append it to the open chunk, index it, publish the
    /// event, and seal the chunk when it is full — bytes, then row, then
    /// event, then upload.
    pub(super) async fn write_segment(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        params: &StreamParameters,
        cut: PartCut,
    ) -> Result<(), RecordError> {
        // The recorder cuts no parts, so a cut is always a whole segment.
        let (Some(open), Some(duration)) = (cut.opens, cut.closes) else {
            return Ok(());
        };
        let body = self
            .muxer
            .build_segment(params, &cut.frames, duration)
            .await?;
        // Allocated when this segment started accumulating, so an analyzer
        // that already stamped an event with it names this exact row.
        let segment_id = self.next_segment_id(recording_id);
        let started = std::time::Instant::now();
        let appended = self
            .chunk
            .append(
                recording_id,
                sequence,
                open.started_at,
                duration,
                body,
                cut.motion,
            )
            .await?;
        histogram!("falcon_recorder_segment_append_seconds",
            "muxer" => self.muxer.name())
        .record(started.elapsed().as_secs_f64());
        let bytes_len = appended.range.len;
        let key_str = appended.key;

        let row = Segment {
            id: segment_id,
            recording_id,
            camera_id: self.config.camera_id,
            sequence,
            started_at: open.started_at,
            duration_seconds: duration.as_secs_f64(),
            size_bytes: bytes_len,
            storage_key: key_str.clone(),
            byte_offset: appended.range.offset,
            content_type: self.muxer.content_type().to_string(),
            is_keyframe_aligned: open.starts_on_keyframe,
        };
        self.segments.insert(&row).await?;
        if let Some(meter) = &self.meter {
            meter.footage(open.started_at, duration);
        }

        self.event_bus
            .publish(Event::new(EventPayload::SegmentWritten(
                SegmentWrittenEvent {
                    camera_id: self.config.camera_id,
                    recording_id,
                    segment_id,
                    sequence,
                    duration_seconds: duration.as_secs_f64(),
                    size_bytes: bytes_len,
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
        self.storage_took(self.chunk.seal_if_full().await?);
        Ok(())
    }
}
