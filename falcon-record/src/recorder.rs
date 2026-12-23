//! Recorder: consumes frames from a single camera, cuts them into segments
//! on keyframe boundaries, hands segments to the muxer, appends each to the
//! camera's open chunk (sealed per fragment when encryption is on, uploaded
//! whole once full, adr/0008), indexes it, and emits `SegmentWritten`
//! events.
//!
//! Every frame is recorded whatever the camera's recording mode: the motion
//! gate's verdict only marks the chunk holding the frame as having motion,
//! and retention keeps or discards the chunk on that mark later
//! (adr/0044).

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{
    BroadcastEventBus, CameraId, CameraMeter, Event, EventBus, EventPayload, RecordingCursors,
    RecordingId, SegmentId, SegmentWrittenEvent,
};
use falcon_db::{ChunkRepo, Recording, RecordingRepo, RecordingStatus, Segment, SegmentRepo};
use falcon_storage::{ChunkStore, ContentType, StorageKey};
use jiff::Timestamp;
use metrics::{counter, histogram};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::chunking::ChunkWriter;
use crate::error::RecordError;
use falcon_ingest::FrameStream;
use falcon_media::SegmentMuxer;
use falcon_media::{FrameKind, MediaFrame, ParameterSets, StreamParameters};
use falcon_media::{LivePartSink, MediaPart};
use falcon_media::{MotionDecision, MotionGate};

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
    /// Target length of one LL-HLS partial segment, in media time
    /// ([stream/hls.md] `EXT-X-PART`), or `None` for a camera that does not
    /// serve LL-HLS. Each segment is muxed as a run of parts of about this
    /// length and is the byte-exact concatenation of them, so this is the
    /// live-edge latency floor, not an extra encoding.
    ///
    /// This defaults to `None` — LL-HLS is opt-in per camera — so a
    /// `..RecorderConfig::defaults_for_camera(..)` that does not set it gets
    /// a recorder that cuts no parts.
    ///
    /// `None` is not "a part as long as a segment": it turns part cutting off
    /// outright, so the recorder emits one fragment per segment exactly as it
    /// did before LL-HLS existed. Spelling the off state as a duration made
    /// that promise depend on the GOP dividing the segment target evenly,
    /// which it usually does not — the part cut fires one frame interval
    /// early while the segment close also waits for a keyframe, so the part
    /// won and the stored object grew a second `moof`+`mdat`.
    pub part_duration: Option<Duration>,
    /// Media length of one chunk (adr/0008): segments are appended to the
    /// open chunk until it holds at least this much, and the chunk is sealed
    /// after the segment that reaches it (`storage.chunk_duration`).
    pub chunk_duration: Duration,
    /// Storage key prefix for this camera's footage. The recorder writes
    /// each chunk under `{key_prefix}/recording-{rid}/chunk-{seq:08}.chunk`,
    /// `seq` being its first segment's sequence (init at
    /// `{key_prefix}/recording-{rid}/init.m4s`); default below is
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
            part_duration: None,
            chunk_duration: Duration::from_secs(60),
            key_prefix: format!("cameras/{camera_id}/segments"),
        }
    }
}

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
    /// Where this camera's recording currently is, published for the
    /// analysis path so detection/face/audio events can name their footage
    /// ([core/recording-cursor]). `None` leaves every event unlinked, which
    /// is the pre-existing behaviour and stays legal everywhere.
    cursors: Option<RecordingCursors>,
    /// Where freshly-muxed parts are published for the live edge
    /// ([stream/hls] `EXT-X-PART`). `None` — a recording-only deployment,
    /// and every recorder unit test — muxes and stores exactly as before.
    parts: Option<Arc<dyn LivePartSink>>,
    /// Told of every segment indexed, so gaps between them are counted
    /// (adr/0059).
    meter: Option<Arc<CameraMeter>>,
}

/// The segment currently accumulating: the parts muxed into it so far, plus
/// the facts fixed when its first part opened.
struct OpenSegment {
    body: Vec<u8>,
    started_at: Timestamp,
    starts_on_keyframe: bool,
    parts: u32,
    /// The gate saw motion in one of its frames.
    motion: bool,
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
            parts: None,
            meter: None,
        }
    }

    /// Publish this camera's parts to the live edge as they are muxed
    /// ([stream/hls] `EXT-X-PART`). Without it the recorder still cuts
    /// parts — a segment is always the concatenation of its parts — it just
    /// has nowhere to send them.
    #[must_use]
    pub fn with_parts(mut self, sink: Arc<dyn LivePartSink>) -> Self {
        self.parts = Some(sink);
        self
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

    /// Report the footage recorded to this camera's meter (adr/0059).
    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Announce a recording and pre-allocate its first segment id.
    fn open_cursor(&self, recording_id: RecordingId) {
        if let Some(cursors) = &self.cursors {
            cursors.open(self.config.camera_id, recording_id, SegmentId::new());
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

        let mut buffer = SegmentBuffer::new(&self.config);
        let mut open_segment: Option<OpenSegment> = None;
        let mut sequence: u64 = 0;
        // Whether the row `recording_id` names has ALREADY been ended: true
        // only in the window where a rollover completed the old recording
        // but failed before starting its successor. The finalization below
        // must not re-end that row — it would overwrite its honest
        // `Completed` status with `Failed`.
        let mut recording_ended = false;

        // Everything after `RecordingRepo::start` funnels through this one
        // result so that EVERY exit path — clean stream end, cancellation,
        // stream error, motion-gate error (recording.md D5), muxer/storage/DB
        // failure, rollover failure — reaches the finalization below (flush
        // best-effort + `RecordingRepo::end`, recording.md steps 4-5). A
        // recording leaked `active` would claim the camera is recording
        // forever, and its last chunk would wait for the chunk sweep.
        let recording_result = self
            .record_frames(
                &mut recording_id,
                &mut sequence,
                &mut recording_ended,
                &mut params,
                &mut buffer,
                &mut open_segment,
                &mut frames,
                &cancel,
            )
            .await;

        // Flush remaining buffer if any (best-effort).
        if let Some(final_cut) = buffer.drain()
            && !final_cut.frames.is_empty()
            && let Err(e) = self
                .emit_part(
                    recording_id,
                    sequence,
                    &params,
                    final_cut,
                    &mut open_segment,
                )
                .await
        {
            warn!(error = %e, "failed to flush final segment");
        }

        // Seal the open chunk, uploading the recording's tail. A failure
        // fails the recording; the chunk stays open in the database and the
        // spool, and boot recovery uploads it.
        let recording_result = match self.chunk.seal().await {
            Ok(()) => recording_result,
            Err(e) => {
                warn!(error = %e, "failed to seal the final chunk; boot recovery will");
                recording_result.and(Err(e))
            }
        };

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

    /// Upload the init segment and drive the frame loop for one recording.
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
        buffer: &mut SegmentBuffer<'_>,
        open_segment: &mut Option<OpenSegment>,
        frames: &mut FrameStream,
        cancel: &CancellationToken,
    ) -> Result<(), RecordError> {
        use futures::StreamExt as _;

        let init_segment = self.muxer.init_segment(params).await?;
        if !init_segment.is_empty() {
            self.upload_init_segment(*recording_id, init_segment)
                .await?;
        }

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
                        // cut (stream/recording.md "Audio track").
                        if matches!(frame.kind, FrameKind::Audio(_)) {
                            buffer.push_audio(frame);
                            continue;
                        }
                        // Past the audio branch every frame is video —
                        // `FrameKind` has exactly the two variants.
                        // Mid-stream codec-configuration change (new in-band
                        // parameter sets — SPS/PPS, plus VPS on H.265 — that
                        // byte-differ from the current ones): roll over to a
                        // fresh recording so the one-init-per-recording model
                        // stays true and playback keeps working
                        // ([stream/recording] parameter rollover).
                        if frame.is_keyframe
                            && let FrameKind::Video(codec) = frame.kind
                            && let Some(sets) =
                                falcon_media::nal::extract_inband_parameter_sets(codec, &frame.payload)
                            && !params.codec_config_eq(&sets)
                        {
                            self.rollover_recording(
                                recording_id,
                                sequence,
                                recording_ended,
                                params,
                                buffer,
                                open_segment,
                                sets,
                                frame.pts,
                            )
                            .await?;
                        }
                        // The verdict marks the frame's chunk; it never
                        // drops the frame (adr/0053). The gate answers
                        // without waiting on analysis.
                        let motion =
                            matches!(self.motion.decide(&frame).await?, MotionDecision::Record);
                        if let Some(late) = self.motion.take_late_motion() {
                            self.mark_late_motion(&frame, late, buffer, open_segment)
                                .await;
                        }
                        if !motion {
                            counter!("falcon_recorder_frames_without_motion_total",
                                "camera" => self.config.camera_id.to_string()).increment(1);
                        }
                        counter!("falcon_recorder_frames_recorded_total",
                            "camera" => self.config.camera_id.to_string()).increment(1);
                        if let Some(cut) = buffer.push(frame, motion)
                            && self
                                .emit_part(*recording_id, *sequence, params, cut, open_segment)
                                .await?
                        {
                            *sequence = sequence.saturating_add(1);
                        }
                    }
                }
            }
        }
    }

    /// Finalize the current recording and start a fresh one with the new
    /// codec configuration ([stream/recording] parameter rollover): drain +
    /// emit the buffered segment (audio partitioned at the changed
    /// keyframe's PTS, exactly like a normal cut — audio at or past the
    /// boundary belongs to the NEW recording's first segment, never the old
    /// recording's final one), end the recording `Completed`, adopt the
    /// in-band parameter sets (SPS/PPS, plus VPS on H.265; clearing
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
    async fn rollover_recording(
        &self,
        recording_id: &mut RecordingId,
        sequence: &mut u64,
        recording_ended: &mut bool,
        params: &mut StreamParameters,
        buffer: &mut SegmentBuffer<'_>,
        open_segment: &mut Option<OpenSegment>,
        sets: ParameterSets,
        boundary_pts: Duration,
    ) -> Result<(), RecordError> {
        if let Some(cut) = buffer.drain_before(boundary_pts)
            && !cut.frames.is_empty()
        {
            self.emit_part(*recording_id, *sequence, params, cut, open_segment)
                .await?;
        }
        // A rollover that could not finalize leaves nothing to append to:
        // the new recording opens its own segment from its own first part.
        *open_segment = None;
        // A chunk never spans recordings: the old one's tail is uploaded
        // before the recording is ended.
        self.chunk.seal().await?;
        self.recordings
            .end(*recording_id, Timestamp::now(), RecordingStatus::Completed)
            .await?;
        *recording_ended = true;

        params.vps = sets.vps;
        params.sps = sets.sps;
        params.pps = sets.pps;
        params.width = None;
        params.height = None;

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
        // `init_segment` also resets the muxer's fragment numbering.
        let init_segment = self.muxer.init_segment(params).await?;
        if !init_segment.is_empty() {
            self.upload_init_segment(*recording_id, init_segment)
                .await?;
        }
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
    /// after the gate had answered without it (adr/0053): the part and
    /// segment being cut, the open chunk, and the sealed chunks awaiting
    /// their tier that end after it. The PTS maps to wall time through
    /// `frame`, the frame being recorded. A failed database mark is logged
    /// and the recording goes on: the gate marks the frames that follow.
    async fn mark_late_motion(
        &self,
        frame: &MediaFrame,
        late: Duration,
        buffer: &mut SegmentBuffer<'_>,
        open_segment: &mut Option<OpenSegment>,
    ) {
        let behind = jiff::SignedDuration::try_from(frame.pts.saturating_sub(late))
            .unwrap_or(jiff::SignedDuration::ZERO);
        let from = frame
            .received_at
            .checked_sub(behind)
            .unwrap_or(frame.received_at);
        buffer.motion = true;
        if let Some(segment) = open_segment.as_mut() {
            segment.motion = true;
        }
        counter!("falcon_recorder_late_motion_total",
            "camera" => self.config.camera_id.to_string())
        .increment(1);
        match self.chunk.mark_motion_after(from).await {
            Ok(marked) => debug!(%from, marked, "marked motion analysis reported late"),
            Err(e) => warn!(error = %e, %from, "failed to mark late motion on sealed chunks"),
        }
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
        // Record the init key on the recording row so HLS resolves it from
        // the row instead of reconstructing it from a media segment key
        // (db/schema.md migration 0004, stream/hls.md init resolution).
        self.recordings.set_init_key(recording_id, &key_str).await?;
        Ok(())
    }

    /// Mux one part, append it to the open segment, publish it to the live
    /// edge, and finalize the segment when the part closes it.
    ///
    /// Returns `true` when a segment was finalized, which is when the
    /// caller advances the sequence.
    ///
    /// The segment is written to storage **once**, as the concatenation of
    /// its parts: parts are published to the live edge from memory and never
    /// stored, so LL-HLS costs the disk nothing over plain HLS
    /// ([operations/host-setup.md] "Write budget").
    async fn emit_part(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        params: &StreamParameters,
        cut: PartCut,
        open: &mut Option<OpenSegment>,
    ) -> Result<bool, RecordError> {
        if let Some(SegmentOpen {
            started_at,
            starts_on_keyframe,
        }) = cut.opens
        {
            *open = Some(OpenSegment {
                body: Vec::new(),
                started_at,
                starts_on_keyframe,
                parts: 0,
                motion: false,
            });
        }
        // A part with nothing open predates the recording's first segment
        // (or follows a finalize that failed); there is nowhere to append it.
        let Some(segment) = open.as_mut() else {
            return Ok(false);
        };

        let first_in_segment = segment.parts == 0;
        let bytes = self
            .muxer
            .build_part(params, &cut.frames, cut.duration, first_in_segment)
            .await?;
        if let Some(sink) = &self.parts {
            sink.publish_part(MediaPart {
                recording_id,
                segment_sequence: sequence,
                index: segment.parts,
                duration: cut.duration,
                independent: cut.independent,
                bytes: bytes.clone(),
            });
        }
        segment.body.extend_from_slice(&bytes);
        segment.parts += 1;
        segment.motion |= cut.motion;

        let Some(segment_duration) = cut.closes else {
            return Ok(false);
        };
        let segment = open.take().unwrap_or_else(|| unreachable!());
        self.finalize_segment(recording_id, sequence, segment, segment_duration)
            .await?;
        Ok(true)
    }

    /// Append the accumulated segment to the open chunk, index it, publish
    /// the event, and seal the chunk when it is full — bytes, then row, then
    /// event ([stream/recording] D1), then upload.
    async fn finalize_segment(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        segment: OpenSegment,
        duration: Duration,
    ) -> Result<(), RecordError> {
        let body = Bytes::from(segment.body);
        // Allocated when this segment started accumulating, so an analyzer
        // that already stamped an event with it names this exact row.
        let segment_id = self.next_segment_id(recording_id);
        let started = std::time::Instant::now();
        let appended = self
            .chunk
            .append(
                recording_id,
                sequence,
                segment.started_at,
                duration,
                body,
                segment.motion,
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
            started_at: segment.started_at,
            duration_seconds: duration.as_secs_f64(),
            size_bytes: bytes_len,
            storage_key: key_str.clone(),
            byte_offset: appended.range.offset,
            content_type: self.muxer.content_type().to_string(),
            is_keyframe_aligned: segment.starts_on_keyframe,
        };
        self.segments.insert(&row).await?;
        if let Some(meter) = &self.meter {
            meter.footage(segment.started_at, duration);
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
        counter!("falcon_recorder_parts_total",
            "camera" => self.config.camera_id.to_string())
        .increment(u64::from(segment.parts));
        debug!(
            camera_id = %self.config.camera_id,
            %segment_id,
            sequence,
            parts = segment.parts,
            bytes = bytes_len,
            "segment written"
        );
        self.chunk.seal_if_full().await
    }
}

// ---------------------------------------------------------------------------
// SegmentBuffer
// ---------------------------------------------------------------------------

/// Result of pushing a frame: a finalized segment, or `None` if buffering.
struct SegmentBuffer<'a> {
    cfg: &'a RecorderConfig,
    frames: Vec<MediaFrame>,
    /// Parallel audio buffer (stream/recording.md "Audio track"): audio
    /// frames accumulate here and, at a cut, whichever fall inside the
    /// emitted segment's PTS span ride out with it. Audio never influences
    /// the cut decision.
    audio: Vec<MediaFrame>,
    started_at: Option<Timestamp>,
    started_on_keyframe: bool,
    /// PTS of the open segment's first video frame.
    first_pts: Option<Duration>,
    /// PTS of the open *part*'s first video frame.
    part_first_pts: Option<Duration>,
    /// The open part starts on a keyframe.
    part_independent: bool,
    /// PTS of the last video frame accepted into the open segment.
    ///
    /// Two things need it, both of them about the part row Falcon publishes.
    /// A part's media duration runs to where the *next* part begins, so the
    /// cut has to be taken one frame early to keep that span inside
    /// `PART-TARGET` ([stream/hls.md] `EXT-X-PART-INF`, RFC 8216bis
    /// §4.4.4.9); predicting where the next frame lands needs the previous
    /// interval. And a motion gate that skips frames leaves a hole in PTS
    /// that is not media this part contains, so a part must be closed at the
    /// last frame it actually holds rather than stretched across the gap.
    last_pts: Option<Duration>,
    /// Largest inter-frame interval seen so far in this recording.
    ///
    /// Two jobs, and both need it to span the whole recording rather than
    /// reset per part. It is the predictor for "would one more frame carry
    /// this part past `PART-TARGET`", which has to use the *worst* interval:
    /// integer-millisecond PTS makes a nominally constant rate alternate —
    /// 28 fps lands on 35, 36, 36, 35 — so a predictor holding the last
    /// value picks 35 exactly when the next gap is 36. A per-part estimate
    /// restarts at zero every few frames and is wrong precisely when a cut
    /// is imminent.
    ///
    /// It is also the yardstick for what counts as a *discontinuity*. A
    /// slow camera is not a gap: at 1 fps every interval exceeds a 0.5 s
    /// part target, and treating those as holes emitted one zero-duration
    /// part per frame.
    max_interval: Duration,
    /// The most recent ordinary (non-hole) interval, carried across segment
    /// boundaries so a fresh segment starts from this camera's known cadence
    /// rather than from no yardstick at all.
    last_interval: Duration,
    /// A segment is accumulating. Distinct from `frames.is_empty()`, which
    /// is momentarily true mid-segment right after a part boundary.
    segment_open: bool,
    /// The gate saw motion in one of `frames`.
    motion: bool,
}

/// One fragment the recorder muxes and appends to the open segment: the
/// frames accumulated since the previous part boundary, plus where the part
/// sits in its segment ([stream/hls.md] `EXT-X-PART`).
///
/// Every fragment the recorder writes is a part. A segment that fits in one
/// part is the degenerate case, byte-identical to the pre-LL-HLS output.
struct PartCut {
    frames: Vec<MediaFrame>,
    /// This part's own media duration.
    duration: Duration,
    /// The part starts on a keyframe and is therefore independently
    /// decodable (`INDEPENDENT=YES`).
    independent: bool,
    /// Set when this part opens a segment.
    opens: Option<SegmentOpen>,
    /// Set when this part closes its segment, carrying the segment's
    /// total media duration.
    closes: Option<Duration>,
    /// The gate saw motion in one of its frames.
    motion: bool,
}

/// The segment-level facts fixed at the moment its first part opens.
struct SegmentOpen {
    started_at: Timestamp,
    starts_on_keyframe: bool,
}

impl<'a> SegmentBuffer<'a> {
    fn new(cfg: &'a RecorderConfig) -> Self {
        Self {
            cfg,
            frames: Vec::with_capacity(120),
            audio: Vec::new(),
            started_at: None,
            started_on_keyframe: false,
            first_pts: None,
            part_first_pts: None,
            part_independent: false,
            last_pts: None,
            max_interval: Duration::ZERO,
            last_interval: Duration::ZERO,
            segment_open: false,
            motion: false,
        }
    }

    /// Buffer an audio frame alongside the open video segment. Audio is
    /// carried by video segments; while no segment is open (before the first
    /// video frame of a recording, or after a stall closed one) the frame is
    /// dropped — there is nowhere durable for it (stream/recording.md
    /// "Audio track").
    fn push_audio(&mut self, frame: MediaFrame) {
        if !self.segment_open {
            return;
        }
        self.audio.push(frame);
    }

    /// Split the audio buffer at the cut boundary: frames with `pts <
    /// boundary` belong to the emitted fragment, the rest to the next one. An
    /// audio frame straddling the boundary belongs to the fragment containing
    /// its `pts` (stream/recording.md "Audio track"). Parts partition audio
    /// by the same rule segments do, only at a finer boundary.
    fn take_audio_before(&mut self, boundary: Duration) -> Vec<MediaFrame> {
        let (out, keep) = std::mem::take(&mut self.audio)
            .into_iter()
            .partition(|a| a.pts < boundary);
        self.audio = keep;
        out
    }

    /// Begin a segment (and its first part) at `frame`.
    fn open_segment(&mut self, frame: &MediaFrame) {
        // The cadence estimate describes the segment being cut, not the
        // recording: carrying the running maximum across segments meant one
        // stutter was remembered until the stream ended. It is re-seeded from
        // this camera's most recent ordinary interval rather than zeroed,
        // because zero is not "no stutter", it is "no yardstick" — and the
        // bootstrap bar that stands in for a missing yardstick is the tighter
        // of the two for any camera slower than about two thirds of its part
        // target, which turned an ordinary slow frame into a hole once per
        // segment.
        self.max_interval = self.last_interval;
        self.started_at = Some(frame.received_at);
        self.started_on_keyframe = frame.is_keyframe;
        self.first_pts = Some(frame.pts);
        self.part_first_pts = Some(frame.pts);
        self.part_independent = frame.is_keyframe;
        self.last_pts = Some(frame.pts);
        self.segment_open = true;
    }

    /// The segment-open facts, consumed by whichever part opens the segment.
    fn take_open(&mut self, first_part: bool) -> Option<SegmentOpen> {
        first_part.then(|| SegmentOpen {
            started_at: self.started_at.unwrap_or_else(Timestamp::now),
            starts_on_keyframe: self.started_on_keyframe,
        })
    }

    /// Buffer a video frame the gate judged (`motion`). A cut never holds
    /// the frame that triggers it, which opens the next part, so the cut
    /// carries the motion of the frames before it.
    fn push(&mut self, frame: MediaFrame, motion: bool) -> Option<PartCut> {
        let before = self.motion;
        match self.push_frame(frame) {
            Some(mut cut) => {
                cut.motion = before;
                self.motion = motion;
                Some(cut)
            }
            None => {
                self.motion |= motion;
                None
            }
        }
    }

    fn push_frame(&mut self, frame: MediaFrame) -> Option<PartCut> {
        if !self.segment_open {
            self.open_segment(&frame);
            self.frames.push(frame);
            return None;
        }

        let segment_elapsed = self
            .first_pts
            .map(|first| frame.pts.saturating_sub(first))
            .unwrap_or_default();
        let interval = self
            .last_pts
            .map(|last| frame.pts.saturating_sub(last))
            .unwrap_or_default();
        // A discontinuity — a motion gate that was closed, or a stream that
        // stalled — is media that does not exist, so it belongs to no part:
        // the open part ends at the last frame it actually holds. Without
        // this a camera idle for five minutes publishes
        // `EXT-X-PART:DURATION=300.000`.
        //
        // Measured against how fast this camera actually runs, never against
        // the part target: at 1 fps every interval exceeds a 0.5 s target,
        // and calling those holes emitted one zero-duration part per frame.
        // A hole is three times the worst interval seen *and* longer than a
        // part. Until an interval has been seen at all there is no yardstick
        // and nothing is a gap.
        // Three times the widest interval seen, floored at a whole part. Before
        // any interval has been seen there is no yardstick, so a hole has to
        // clear four part targets to count — enough that a camera slower than
        // its part target is not mistaken for a stalled one on its very first
        // interval, while a genuine stall at the head of a recording still
        // registers.
        // With LL-HLS off there is no part target, but a hole is still a
        // hole: a gated camera's idle period must not be billed to the
        // segment's only fragment. The segment target stands in as the
        // yardstick there.
        let gap_yardstick = self
            .cfg
            .part_duration
            .unwrap_or(self.cfg.target_segment_duration);
        let gap = if self.max_interval.is_zero() {
            interval > gap_yardstick * 4
        } else {
            interval > gap_yardstick.max(self.max_interval * 3)
        };
        // The hole ends the last frame's display, one typical interval after
        // its PTS — not at the PTS itself, which would emit a zero-length
        // `EXT-X-PART` row whenever the hole landed on a part boundary.
        let frame_display = if self.max_interval.is_zero() {
            interval.min(gap_yardstick)
        } else {
            self.max_interval
        };
        let part_boundary = if gap {
            self.last_pts
                .map_or(frame.pts, |last| last.saturating_add(frame_display))
        } else {
            frame.pts
        };
        let part_elapsed = self
            .part_first_pts
            .map(|first| part_boundary.saturating_sub(first))
            .unwrap_or_default();
        // The part currently accumulating is the segment's first iff no
        // earlier part has been emitted, which is exactly "the segment's
        // start is still this part's start".
        let first_part = self.first_pts == self.part_first_pts;

        // A discontinuity ends the segment, not merely the open part. A
        // segment whose `EXTINF` spans a hole cannot be tiled by parts that
        // exclude it, and it reports a duration no player can reconcile with
        // `TARGETDURATION`. Closing here is what `EXT-X-DISCONTINUITY` is
        // for, and it leaves every segment's parts summing to its own length.
        if gap && !self.frames.is_empty() {
            let segment_elapsed = self
                .first_pts
                .map(|first| part_boundary.saturating_sub(first))
                .unwrap_or_default();
            let cut = self.close_segment(segment_elapsed, part_elapsed, part_boundary, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // The cut decision: we want to cut on a keyframe BOUNDARY, so we
        // cut BEFORE adding the keyframe if the segment has reached target.
        if segment_elapsed >= self.cfg.target_segment_duration && frame.is_keyframe {
            let cut = self.close_segment(segment_elapsed, part_elapsed, frame.pts, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // Safety: also cut if max duration exceeded, even without a keyframe.
        if segment_elapsed >= self.cfg.max_segment_duration {
            warn!(
                "cutting segment without keyframe after {:.1}s",
                segment_elapsed.as_secs_f32()
            );
            let cut = self.close_segment(segment_elapsed, part_elapsed, frame.pts, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // Part boundary: the same cut-before-the-frame rule, one level down.
        // A part never re-seeds with the frame that triggered it; that frame
        // simply opens the next part.
        //
        // Where this differs from the segment rule is that the emitted
        // duration is a *promise*: `PART-TARGET` advertises a ceiling every
        // `EXT-X-PART` row must honour (RFC 8216bis §4.4.4.9, "MUST be less
        // than or equal to"). A part's span runs to where the next part
        // starts, so cutting once the span has already reached the target
        // always overshoots by whatever the frame interval is — invisible at
        // 20/25/30 fps where 0.5 s divides evenly, a violation at 15 fps
        // (0.533) or 12.5 fps (0.560). So the cut is taken one frame early:
        // if landing another frame would carry the span past the target,
        // this part ends here instead.
        // Outside a discontinuity the cut always lands on `frame.pts`, so
        // consecutive parts abut and their durations sum to the segment's.
        // Clamping a contiguous part back to its last frame would keep the
        // ceiling but silently drop the media time between them, and an
        // LL-HLS player derives the live edge from parts tiling the segment.
        // Conformance is not this function's to guarantee alone: the
        // assembler advertises a `PART-TARGET` that covers what was actually
        // published ([stream/hls.md] `EXT-X-PART-INF`), so an interval that
        // outruns the estimate widens the promise instead of breaking it.
        if let Some(part_target) = self.cfg.part_duration {
            // Clamped to the target: an estimate at or above it makes
            // `predicted` exceed the target for every frame past the first,
            // which is one part per frame. A camera genuinely slower than its
            // part target still gets one frame per part — that is honest —
            // but a hiccup must not put a fast camera there.
            let estimate = self.max_interval.max(interval).min(part_target);
            let predicted = part_elapsed + estimate;
            if !self.frames.is_empty() && predicted > part_target {
                let audio_out = self.take_audio_before(part_boundary);
                let mut frames_out = std::mem::take(&mut self.frames);
                frames_out.extend(audio_out);
                let cut = PartCut {
                    frames: frames_out,
                    duration: part_elapsed,
                    independent: self.part_independent,
                    opens: self.take_open(first_part),
                    closes: None,
                    motion: false,
                };
                self.part_first_pts = Some(frame.pts);
                self.part_independent = frame.is_keyframe;
                self.last_pts = Some(frame.pts);
                self.last_interval = interval;
                self.max_interval = self.max_interval.max(interval);
                self.frames.push(frame);
                return Some(cut);
            }
        }

        self.last_pts = Some(frame.pts);
        // Both sites are reached only when this frame is not a hole — a hole
        // returns above, having closed the segment — so the estimate is
        // already never learned from one, as [stream/hls.md] says.
        self.last_interval = interval;
        self.max_interval = self.max_interval.max(interval);
        self.frames.push(frame);
        None
    }

    /// Close the open segment at `boundary`, emitting its final part.
    fn close_segment(
        &mut self,
        segment_elapsed: Duration,
        part_elapsed: Duration,
        boundary: Duration,
        first_part: bool,
    ) -> PartCut {
        let audio_out = self.take_audio_before(boundary);
        let mut frames_out = std::mem::take(&mut self.frames);
        frames_out.extend(audio_out);
        frames_out.shrink_to_fit();
        let cut = PartCut {
            frames: frames_out,
            duration: part_elapsed,
            independent: self.part_independent,
            opens: self.take_open(first_part),
            closes: Some(segment_elapsed),
            motion: false,
        };
        self.segment_open = false;
        cut
    }

    /// [`Self::drain`] for a parameter rollover: the buffered video drains
    /// wholesale (it all precedes the changed keyframe in stream order), but
    /// audio is partitioned at the rollover boundary exactly like a normal
    /// cut — frames with `pts < boundary` ride out with the old recording's
    /// final segment, frames at or past it stay buffered for the NEW
    /// recording's first segment (stream/recording.md "Audio track": an
    /// audio frame belongs to the segment containing its `pts`).
    fn drain_before(&mut self, boundary: Duration) -> Option<PartCut> {
        if !self.segment_open {
            // No open segment: any buffered audio has nowhere durable in the
            // old recording; whatever is at/past the boundary still opens
            // the new recording's first segment. (Reachable only when the
            // rollover keyframe is the recording's very first video frame.)
            self.audio.retain(|a| a.pts >= boundary);
            return None;
        }
        Some(self.close_final(Some(boundary)))
    }

    fn drain(&mut self) -> Option<PartCut> {
        if !self.segment_open {
            self.audio.clear();
            return None;
        }
        Some(self.close_final(None))
    }

    /// Close the open segment at end-of-stream or rollover. `boundary`
    /// partitions audio when one is given; without one the final segment
    /// takes whatever audio is still buffered.
    fn close_final(&mut self, boundary: Option<Duration>) -> PartCut {
        let first_part = self.first_pts == self.part_first_pts;
        let last_pts = self.frames.last().map(|f| f.pts).unwrap_or_default();
        let segment_elapsed = self
            .first_pts
            .take()
            .map(|first| last_pts.saturating_sub(first))
            .unwrap_or_default();
        let part_elapsed = self
            .part_first_pts
            .take()
            .map(|first| last_pts.saturating_sub(first))
            .unwrap_or_default();
        let mut frames = std::mem::take(&mut self.frames);
        match boundary {
            Some(boundary) => {
                let mut audio_out = self.take_audio_before(boundary);
                frames.append(&mut audio_out);
            }
            None => frames.append(&mut self.audio),
        }
        let opens = self.take_open(first_part);
        self.started_at = None;
        self.segment_open = false;
        PartCut {
            frames,
            duration: part_elapsed,
            independent: self.part_independent,
            opens,
            closes: Some(segment_elapsed),
            motion: std::mem::take(&mut self.motion),
        }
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
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    /// Scenarios a discontinuity must survive, each one a defect found in
    /// review of an earlier attempt at this code.
    ///
    /// A hole is not evidence about how fast the camera runs, and an earlier
    /// version folded the hole's own length into the interval estimate. That
    /// single line made every later frame its own part (the estimate now
    /// exceeded the part target on its own) and simultaneously blinded the
    /// gap detector, so a second, larger hole was billed to a part verbatim —
    /// the 300-second `EXT-X-PART` row this whole mechanism exists to stop.
    #[test]
    fn a_discontinuity_does_not_poison_what_follows_it() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        let camera_id = CameraId::new();
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_secs(2),
            max_segment_duration: Duration::from_secs(8),
            part_duration: Some(Duration::from_millis(500)),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };

        // A 3s hole mid-recording, then 60 ordinary 30fps frames.
        let mut buffer = SegmentBuffer::new(&cfg);
        let mut cuts = Vec::new();
        for i in 0..15u64 {
            if let Some(c) = buffer.push_frame(video(i * 33, i == 0)) {
                cuts.push(c);
            }
        }
        // A 3s hole: past the part target, but under `max_segment_duration`,
        // so it reaches the gap branch rather than the segment-overrun path.
        for i in 0..60u64 {
            let pts = 3_000 + 15 * 33 + i * 33;
            if let Some(c) = buffer.push_frame(video(pts, false)) {
                cuts.push(c);
            }
        }
        // Everything after the hole should still be cut at roughly the part
        // target. A single frame's worth is the signature of a poisoned
        // interval estimate: the predictor believes one more frame will
        // always overrun, so it cuts on every frame forever.
        let one_frame_parts = cuts
            .iter()
            .filter(|c| c.duration <= Duration::from_millis(40))
            .count();
        assert!(
            one_frame_parts <= 2,
            "a hole must not shrink every later part to a single frame; got {one_frame_parts} \
             one-frame parts out of {} ({:?})",
            cuts.len(),
            cuts.iter()
                .map(|c| c.duration.as_millis())
                .collect::<Vec<_>>(),
        );

        // Two holes: the second must still be recognised as a hole.
        let mut buffer = SegmentBuffer::new(&cfg);
        buffer.push_frame(video(0, true));
        for i in 1..10u64 {
            buffer.push_frame(video(i * 33, false));
        }
        buffer.push_frame(video(3_000, false));
        for i in 1..10u64 {
            buffer.push_frame(video(3_000 + i * 33, false));
        }
        let mut worst = Duration::ZERO;
        if let Some(c) = buffer.push_frame(video(20_000, false)) {
            worst = worst.max(c.duration);
        }
        assert!(
            worst < Duration::from_secs(5),
            "a second, larger hole was billed to a part: {worst:?}"
        );
    }

    /// A stall before any interval has been observed is still a stall.
    #[test]
    fn a_hole_at_the_very_start_of_a_recording_is_a_discontinuity() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        let camera_id = CameraId::new();
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_secs(2),
            max_segment_duration: Duration::from_secs(8),
            part_duration: Some(Duration::from_millis(500)),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let mut buffer = SegmentBuffer::new(&cfg);
        buffer.push_frame(video(0, true));
        let cut = buffer
            .push_frame(video(300_000, false))
            .expect("a 5-minute stall must close something");
        assert!(
            cut.duration < Duration::from_secs(5),
            "the stall was billed to the part: {:?}",
            cut.duration
        );
    }

    /// A camera whose every frame is its own part must not emit an
    /// `EXT-X-PART` row of length zero when a hole lands on a boundary.
    #[test]
    fn no_part_is_ever_zero_length() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        let camera_id = CameraId::new();
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_secs(2),
            max_segment_duration: Duration::from_secs(8),
            part_duration: Some(Duration::from_millis(500)),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        // 1 fps: each frame is its own part. Then a real gap.
        let mut buffer = SegmentBuffer::new(&cfg);
        let mut cuts = Vec::new();
        for i in 0..4u64 {
            if let Some(c) = buffer.push_frame(video(i * 1000, i == 0)) {
                cuts.push(c);
            }
        }
        if let Some(c) = buffer.push_frame(video(304_000, false)) {
            cuts.push(c);
        }
        for c in &cuts {
            assert!(
                c.duration > Duration::ZERO,
                "a zero-length part was emitted: {:?}",
                cuts.iter().map(|c| c.duration).collect::<Vec<_>>()
            );
        }
    }

    /// The parts of a segment must **tile** it: consecutive parts abut, and
    /// their durations sum to the segment's own.
    ///
    /// A property test rather than a fixture because the failures here are
    /// rate-dependent and invisible to hand-picked numbers. An earlier cut
    /// rule clamped an over-long part back to its last frame, which held a
    /// ceiling but silently dropped the media time between that frame and
    /// the next — on a 30 fps stream with an occasional dropped frame it lost
    /// 18% of the segment. An LL-HLS player derives the live edge from parts
    /// tiling their segment, so that drift is the defect, not a rounding
    /// detail. `target_segment_duration` is deliberately short so the
    /// property actually exercises segment closes; a long one made an earlier
    /// version of this test step over the segment-close path entirely, which
    /// is exactly where a conformance bug was hiding.
    #[test]
    fn a_segments_parts_tile_it_exactly() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        proptest!(|(
            fps in 1u64..61,
            part_ms in 100u64..2001,
            frames in 4usize..300,
            keyframe_every in 2usize..40,
            // Real streams are not metronomes. Dropped frames, a rate that
            // halves under low light, and outright holes are all ordinary,
            // and each one has broken a previous version of this cutter — a
            // property that generates only uniform intervals cannot see any
            // of them.
            drop_every in 3usize..40,
            slow_after in 2usize..300,
            hole_at in 2usize..300,
        )| {
            let camera_id = CameraId::new();
            let cfg = RecorderConfig {
                target_segment_duration: Duration::from_secs(2),
                max_segment_duration: Duration::from_secs(4),
                part_duration: Some(Duration::from_millis(part_ms)),
                ..RecorderConfig::defaults_for_camera(camera_id)
            };
            let mut buffer = SegmentBuffer::new(&cfg);
            let interval_us = 1_000_000 / fps;
            let mut open = Duration::ZERO;
            let mut pts_us: u64 = 0;
            for i in 0..frames {
                if i > 0 {
                    // Halve the rate partway through, drop the occasional
                    // frame, and punch one real hole.
                    let step = if i >= slow_after { interval_us * 2 } else { interval_us };
                    pts_us += if i % drop_every == 0 { step * 2 } else { step };
                    if i == hole_at {
                        pts_us += 30_000_000;
                    }
                }
                let pts_ms = pts_us / 1000;
                let Some(cut) = buffer.push_frame(video(pts_ms, i % keyframe_every == 0)) else {
                    continue;
                };
                // A contiguous stream never produces an empty part: one
                // frame is the floor, and a zero-length EXT-X-PART row is
                // meaningless to a player.
                prop_assert!(
                    cut.duration > Duration::ZERO,
                    "zero-duration part at {fps} fps with a {part_ms}ms target",
                );
                open += cut.duration;
                if let Some(segment) = cut.closes {
                    prop_assert_eq!(
                        open, segment,
                        "parts summing {:?} do not tile their {:?} segment at {} fps",
                        open, segment, fps,
                    );
                    open = Duration::ZERO;
                }
            }
        });
    }

    /// `cameras.*.llhls` defaults off, and `config.rs` justifies that default
    /// by promising the stored bytes do not change: "the recorder emits
    /// exactly one part per segment, which is byte-identical to the
    /// pre-LL-HLS output". That promise is what makes the flag safe to
    /// default off and flip on later, so it is worth a test rather than a
    /// comment — footage that is already written cannot be re-recorded.
    #[test]
    fn a_camera_not_serving_ll_hls_stores_one_fragment_per_segment() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        // A GOP is rarely an exact multiple of the segment target: 25 fps
        // with a 60-frame GOP is 2.4 s against a 2 s target, and is an
        // ordinary surveillance setting rather than a corner case.
        for (fps, gop) in [(30u64, 45usize), (25, 60), (30, 60), (15, 45)] {
            // Exactly what `camera_registry` builds when `llhls = false`.
            let cfg = RecorderConfig {
                target_segment_duration: Duration::from_secs(2),
                part_duration: None,
                ..RecorderConfig::defaults_for_camera(CameraId::new())
            };
            let mut buffer = SegmentBuffer::new(&cfg);
            let interval_us = 1_000_000 / fps;
            let mut parts_in_segment = 0usize;
            for i in 0..(fps as usize * 12) {
                let pts_ms = (i as u64 * interval_us) / 1000;
                let Some(cut) = buffer.push_frame(video(pts_ms, i % gop == 0)) else {
                    continue;
                };
                parts_in_segment += 1;
                if cut.closes.is_some() {
                    assert_eq!(
                        parts_in_segment, 1,
                        "a camera with LL-HLS off stored a segment of {parts_in_segment} \
                         fragments at {fps} fps with a {gop}-frame GOP; every fragment past \
                         the first is a moof+mdat the pre-LL-HLS recorder never wrote",
                    );
                    parts_in_segment = 0;
                }
            }
        }
    }

    /// `max_interval` is the cadence estimate the part cutter predicts with.
    /// It only ever rises, and it spans the whole recording, so one bad
    /// interval is remembered forever: every later part is cut early by that
    /// much, and once the estimate reaches the part target the cutter emits
    /// one part per frame for the rest of the run. That is a `moof` per frame
    /// in the stored object and an `EXT-X-PART` row per frame in the
    /// playlist, each far under the `PART-TARGET` the playlist advertises.
    ///
    /// Both shapes of bad interval are covered: a stutter just under the gap
    /// bar, which is absorbed into the estimate, and a real hole, which
    /// [stream/hls.md] says the estimate is "never updated from".
    #[test]
    fn a_stutter_does_not_permanently_destroy_the_part_cadence() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        // 30 fps with a 2 s segment target and a 0.5 s part target. The
        // nominal cadence is whatever an undisturbed run produces; what must
        // not change is that a hiccup changes it.
        let cadence = |hiccup_ms: u64| {
            let cfg = RecorderConfig {
                target_segment_duration: Duration::from_secs(2),
                part_duration: Some(Duration::from_millis(500)),
                ..RecorderConfig::defaults_for_camera(CameraId::new())
            };
            let mut buffer = SegmentBuffer::new(&cfg);
            let mut pts_us: u64 = 0;
            let mut parts = 0usize;
            let mut per_segment = Vec::new();
            for i in 0..300 {
                if i > 0 {
                    pts_us += 33_333;
                    if i == 45 {
                        pts_us += hiccup_ms * 1000;
                    }
                }
                let Some(cut) = buffer.push_frame(video(pts_us / 1000, i % 60 == 0)) else {
                    continue;
                };
                parts += 1;
                if cut.closes.is_some() {
                    per_segment.push(parts);
                    parts = 0;
                }
            }
            per_segment
        };

        let undisturbed = cadence(0);
        let steady = *undisturbed.last().expect("the run closes segments");
        assert!(
            undisturbed[1..].iter().all(|&n| n == steady),
            "the undisturbed run must itself be steady, got {undisturbed:?}",
        );
        for hiccup_ms in [400u64, 30_000] {
            let observed = cadence(hiccup_ms);
            // A hiccup adds media time, so the run may close a different
            // number of segments. The segment holding the hiccup is also
            // allowed to be odd. What must not differ is the cadence every
            // segment after it settles at.
            assert!(
                observed[2..].iter().all(|&n| n == steady),
                "a {hiccup_ms}ms hiccup outlived its own segment: ran {observed:?}, \
                 expected {steady} parts per segment after it as in {undisturbed:?}",
            );
        }
    }

    /// The hole bar is "three times the widest interval seen", and before any
    /// interval has been seen there is no yardstick so a tighter bootstrap
    /// bar of four part targets applies. Resetting the cadence estimate at
    /// each segment therefore re-arms that bootstrap bar once per segment —
    /// and for any camera slower than about two thirds of its part target the
    /// bootstrap bar is *tighter* than the learned one, so an ordinary slow
    /// frame at the head of a segment is misread as a hole: a spurious
    /// discontinuity and a segment cut far short of its target.
    #[test]
    fn a_slow_camera_keeps_its_cadence_across_a_segment_boundary() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        // 1 fps against a 0.5 s part target. The stuttering frame arrives
        // 2.5 s after its predecessor: two and a half times this camera's own
        // interval, inside its 3 s learned hole bar but outside the 2 s
        // bootstrap bar. It lands on the first interval of a fresh segment,
        // which is the only place the bootstrap bar can apply mid-stream.
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_secs(2),
            part_duration: Some(Duration::from_millis(500)),
            ..RecorderConfig::defaults_for_camera(CameraId::new())
        };
        let mut buffer = SegmentBuffer::new(&cfg);
        let mut pts_ms: u64 = 0;
        let mut closed = Vec::new();
        for i in 0..12 {
            if i > 0 {
                pts_ms += 1_000;
                if i == 3 {
                    pts_ms += 1_500;
                }
            }
            if let Some(cut) = buffer.push_frame(video(pts_ms, i % 2 == 0))
                && let Some(segment) = cut.closes
            {
                closed.push(segment);
            }
        }
        assert!(
            closed.iter().all(|d| *d >= cfg.target_segment_duration),
            "a slow frame was misread as a hole and cut a segment short: {closed:?}",
        );
    }

    /// A motion gate that closes leaves a hole in PTS. That hole is not
    /// media any part contains, so it must not be billed to one — before
    /// this was fixed a camera idle for five minutes published
    /// `EXT-X-PART:DURATION=300.000` under a PART-TARGET of 0.5.
    #[test]
    fn a_gating_gap_is_not_billed_to_the_part_that_spans_it() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        let camera_id = CameraId::new();
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_secs(3600),
            max_segment_duration: Duration::from_secs(7200),
            part_duration: Some(Duration::from_millis(500)),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let mut buffer = SegmentBuffer::new(&cfg);
        // Two frames, then the gate shuts for five minutes, then it reopens.
        buffer.push_frame(video(0, true));
        buffer.push_frame(video(100, false));
        let cut = buffer
            .push_frame(video(300_100, false))
            .expect("the gap must close the open part");
        assert!(
            cut.duration <= cfg.part_duration.unwrap(),
            "a 5-minute gating gap was billed to the part: {:?}",
            cut.duration
        );
        assert_eq!(
            cut.duration,
            Duration::from_millis(200),
            "the part spans the frames it holds plus the last one's display \
             time — ending exactly on the final PTS would emit a zero-length \
             part whenever a hole landed on a part boundary"
        );
        assert!(
            cut.closes.is_some(),
            "a discontinuity closes the segment, not just the part: an EXTINF \
             spanning the hole could not be tiled by parts that exclude it"
        );
    }
    use std::time::Duration;

    use falcon_core::{BroadcastEventBus, RecordingCursors};
    use falcon_db::{
        CameraRepo, ChunkState, Pool, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo,
        SqlxSegmentRepo,
    };
    use falcon_storage::{FragmentRange, OpendalStorage, Spool, Storage};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use falcon_ingest::{CameraIngest, SyntheticCameraIngest};
    use falcon_media::AlwaysRecord;
    use falcon_media::VideoCodec;
    use falcon_media::{ConcatSegmentMuxer, Mp4SegmentMuxer};

    /// The chunk repository over `pool`.
    fn chunk_repo(pool: &Pool) -> Arc<dyn ChunkRepo> {
        Arc::new(SqlxChunkRepo::new(pool.clone()))
    }

    /// One fragment's bytes, read back through its index row.
    async fn read_segment(media: &ChunkStore, seg: &Segment) -> Bytes {
        media
            .read_fragment(
                &StorageKey::new(seg.storage_key.clone()).unwrap(),
                seg.camera_id,
                FragmentRange {
                    offset: seg.byte_offset,
                    len: seg.size_bytes,
                },
            )
            .await
            .unwrap()
    }

    async fn setup(camera_id: CameraId) -> (Pool, Arc<ChunkStore>) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cam = falcon_db::Camera {
            id: camera_id,
            name: "c".into(),
            url: "synthetic://".into(),
            transport: "tcp".into(),
            state: falcon_core::CameraState::Healthy,
            state_detail: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        cams.create(&cam).await.unwrap();
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        (pool, Arc::new(ChunkStore::new(storage, Spool::memory())))
    }

    /// The end-to-end guarantee the linkage rests on: the id an analyzer
    /// reads from the cursor mid-segment is the id the recorder later
    /// writes that segment's row under. If these ever diverged, every
    /// stamped event would point at a segment that does not exist.
    #[tokio::test]
    async fn a_segment_lands_under_the_id_the_cursor_published_while_it_buffered() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(60),
            max_segment_duration: Duration::from_millis(200),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let cursors = RecordingCursors::new();
        let recorder = Recorder::new(
            cfg,
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            recordings,
            Arc::new(BroadcastEventBus::new(32)),
        )
        .with_cursors(cursors.clone());

        // Sample the cursor while the recorder runs, exactly as an analyzer
        // would: every observation must correspond to a segment that is
        // written by the time the recording ends.
        let observer = cursors.clone();
        let sampling = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..60 {
                if let Some(pos) = observer.get(camera_id) {
                    if seen.last() != Some(&pos.segment_id) {
                        seen.push(pos.segment_id);
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            seen
        });

        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(10)
            .with_total_frames(120);
        let (params, stream) = ingest.start().await.unwrap();
        let rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let observed = sampling.await.unwrap();
        let written: std::collections::HashSet<_> = segments
            .list_for_recording(rid, u32::MAX, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();

        assert!(!written.is_empty(), "recorder wrote no segments");
        assert!(
            observed.len() > 1,
            "cursor never advanced; the sampler saw {} position(s)",
            observed.len()
        );
        // Every observation except possibly the last names a written
        // segment: the final published id belongs to the segment that was
        // still accumulating when the stream ended and may never be cut.
        let resolvable = observed.iter().filter(|id| written.contains(id)).count();
        assert!(
            resolvable >= observed.len() - 1,
            "observed {observed:?} but only {resolvable} resolve to written segments {written:?}"
        );
    }

    /// The cursor must stop reporting once the recording ends, so events
    /// analyzed afterwards are unlinked rather than attributed to footage
    /// nothing is writing any more.
    #[tokio::test]
    async fn the_cursor_is_cleared_when_the_recording_ends() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let cursors = RecordingCursors::new();
        let recorder = Recorder::new(
            RecorderConfig::defaults_for_camera(camera_id),
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool)),
            Arc::new(BroadcastEventBus::new(32)),
        )
        .with_cursors(cursors.clone());

        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(1))
            .with_keyframe_every(5)
            .with_total_frames(20);
        let (params, stream) = ingest.start().await.unwrap();
        recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            cursors.get(camera_id),
            None,
            "a finished recording must not keep claiming a position"
        );
    }

    /// Collects every published part, in order.
    #[derive(Debug, Default)]
    struct CollectingParts {
        parts: std::sync::Mutex<Vec<MediaPart>>,
    }

    impl LivePartSink for CollectingParts {
        fn publish_part(&self, part: MediaPart) {
            self.parts.lock().expect("parts lock").push(part);
        }
    }

    /// The two invariants LL-HLS rests on, asserted together because they
    /// are the same claim seen from two sides ([stream/hls] `EXT-X-PART`,
    /// [operations/host-setup] "Write budget"):
    ///
    /// 1. every stored segment is the byte-exact concatenation of the parts
    ///    published for it, so the live edge and a catch-up fetch decode the
    ///    same bytes; and
    /// 2. cutting a segment into parts adds **no** storage writes — one
    ///    object per chunk, exactly as without LL-HLS. This is what keeps
    ///    the write budget an eMMC host is sized against unchanged.
    #[tokio::test]
    async fn a_stored_segment_is_its_published_parts_concatenated_and_costs_one_write() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(100),
            max_segment_duration: Duration::from_millis(400),
            part_duration: Some(Duration::from_millis(20)),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let sink = Arc::new(CollectingParts::default());
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(64)),
        )
        .with_parts(sink.clone());

        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(5))
            .with_keyframe_every(20)
            .with_total_frames(200);
        let (params, stream) = ingest.start().await.unwrap();
        let rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        assert!(!segs.is_empty(), "the run must write segments");

        // Cloned out of the guard: the loop below awaits storage reads, and
        // holding a std Mutex across an await is a deadlock waiting for a
        // scheduler that reuses the thread.
        let published: Vec<MediaPart> = sink.parts.lock().expect("parts lock").clone();
        assert!(
            published.len() > segs.len(),
            "a 100ms segment at a 20ms part target must cut several parts per \
             segment: {} parts for {} segments",
            published.len(),
            segs.len()
        );

        for seg in &segs {
            let stored = read_segment(&storage, seg).await;
            let mut concatenated = Vec::new();
            let mut expected_index = 0;
            for part in published
                .iter()
                .filter(|p| p.recording_id == rid && p.segment_sequence == seg.sequence)
            {
                assert_eq!(
                    part.index, expected_index,
                    "part indices are dense and ordered"
                );
                expected_index += 1;
                concatenated.extend_from_slice(&part.bytes);
            }
            assert!(expected_index > 0, "every segment publishes its parts");
            assert_eq!(
                stored.as_ref(),
                concatenated.as_slice(),
                "segment {} must be the byte-exact concatenation of its parts",
                seg.sequence
            );
        }

        // One object per chunk plus the recording's init segment: parts add
        // nothing to the write budget.
        let stored_keys = storage
            .storage()
            .list(format!("cameras/{camera_id}/segments/"), None, usize::MAX)
            .await
            .unwrap();
        let chunk_keys: std::collections::BTreeSet<_> =
            segs.iter().map(|s| s.storage_key.as_str()).collect();
        assert_eq!(
            stored_keys.len(),
            chunk_keys.len() + 1,
            "parts must never be written to storage"
        );
    }

    /// A backend that counts writes: each `put` is one durability point (a
    /// file fsync plus a directory fsync on the filesystem backend).
    struct CountingStorage {
        inner: OpendalStorage,
        puts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Storage for CountingStorage {
        fn name(&self) -> &str {
            "counting"
        }
        async fn put(
            &self,
            key: &StorageKey,
            body: Bytes,
            content_type: falcon_storage::ContentType,
        ) -> Result<(), falcon_storage::StorageError> {
            self.puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.put(key, body, content_type).await
        }
        async fn get(&self, key: &StorageKey) -> Result<Bytes, falcon_storage::StorageError> {
            self.inner.get(key).await
        }
        async fn get_range(
            &self,
            key: &StorageKey,
            offset: u64,
            len: u64,
        ) -> Result<Bytes, falcon_storage::StorageError> {
            self.inner.get_range(key, offset, len).await
        }
        async fn delete(&self, key: &StorageKey) -> Result<(), falcon_storage::StorageError> {
            self.inner.delete(key).await
        }
        async fn head(
            &self,
            key: &StorageKey,
        ) -> Result<Option<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.inner.head(key).await
        }
        async fn list(
            &self,
            prefix: String,
            after: Option<String>,
            limit: usize,
        ) -> Result<Vec<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.inner.list(prefix, after, limit).await
        }
    }

    /// The write budget adr/0036 records: a recording costs one backend
    /// write per chunk (plus its init segment), not one per segment. At the
    /// shipped 2 s segments and 60 s chunks that is 1 durable write per
    /// minute of footage per camera where it was 30. Scaled down here to
    /// 40 ms segments in 200 ms chunks, the ratio is the same shape: several
    /// fragments per chunk, each chunk sealed once it holds a chunk's media,
    /// and every fragment read back from its chunk by its index row.
    #[tokio::test]
    async fn a_recording_costs_one_write_per_chunk_not_per_segment() {
        let camera_id = CameraId::new();
        let (pool, _) = setup(camera_id).await;
        let backend = Arc::new(CountingStorage {
            inner: OpendalStorage::memory().unwrap(),
            puts: std::sync::atomic::AtomicUsize::new(0),
        });
        let media = Arc::new(ChunkStore::new(backend.clone(), Spool::memory()));
        let chunk_duration = Duration::from_millis(200);
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(40),
            max_segment_duration: Duration::from_millis(200),
            chunk_duration,
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let chunks = chunk_repo(&pool);
        let recorder = Recorder::new(
            cfg,
            media.clone(),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunks.clone(),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(64)),
        );
        // 2 s of media: 10 ms frames, a keyframe every 40 ms.
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(10))
            .with_keyframe_every(4)
            .with_total_frames(200);
        let (params, stream) = ingest.start().await.unwrap();
        let rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        let mut by_chunk: std::collections::BTreeMap<String, Vec<&Segment>> =
            std::collections::BTreeMap::new();
        for s in &segs {
            by_chunk.entry(s.storage_key.clone()).or_default().push(s);
        }
        assert!(by_chunk.len() >= 2, "{} chunks", by_chunk.len());
        assert!(
            segs.len() >= 2 * by_chunk.len(),
            "{} segments in {} chunks: a chunk holds several fragments",
            segs.len(),
            by_chunk.len()
        );
        assert_eq!(
            backend.puts.load(std::sync::atomic::Ordering::SeqCst),
            by_chunk.len() + 1,
            "one write per chunk plus the init segment"
        );

        let last = by_chunk.keys().next_back().cloned().unwrap();
        for (key, fragments) in &by_chunk {
            let chunk = chunks.get(key).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
            // The fragments tile the sealed object, in order, from 0.
            let mut offset = 0;
            for s in fragments {
                assert_eq!(s.byte_offset, offset, "{key} has a gap");
                offset += s.size_bytes;
                assert!(!read_segment(&media, s).await.is_empty());
            }
            assert_eq!(chunk.size_bytes, offset);
            // Every chunk but the recording's tail holds a full chunk.
            let held: f64 = fragments.iter().map(|s| s.duration_seconds).sum();
            if *key != last {
                assert!(
                    held >= chunk_duration.as_secs_f64() - 1e-6,
                    "{key} sealed early at {held}s"
                );
            }
        }
        assert!(
            media.spooled().await.unwrap().is_empty(),
            "a finished recording leaves nothing in the spool"
        );
    }

    /// Only a part that begins with a keyframe may claim `INDEPENDENT=YES`;
    /// advertising a non-independent part as independent tells a player it
    /// can start decoding somewhere it cannot.
    #[tokio::test]
    async fn only_keyframe_leading_parts_are_marked_independent() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let sink = Arc::new(CollectingParts::default());
        let recorder = Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(100),
                max_segment_duration: Duration::from_millis(400),
                part_duration: Some(Duration::from_millis(20)),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            storage,
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(64)),
        )
        .with_parts(sink.clone());

        // 200 frames 5 ms apart in media time, a keyframe every 20 (100 ms):
        // the same timeline `SyntheticCameraIngest` would produce, but
        // prebuilt and served as fast as the recorder pulls it, so no
        // producer task, channel, or real sleep sits between the frames and
        // the cut logic (issue #111).
        let frames: Vec<MediaFrame> = (0u32..200)
            .map(|i| {
                let pts = Duration::from_millis(5) * i;
                let mut payload = vec![0x00, 0x00, 0x00, 0x01, b'N', b'A', b'L'];
                payload.extend_from_slice(&i.to_be_bytes());
                MediaFrame {
                    payload: Bytes::from(payload),
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: i % 20 == 0,
                    received_at: Timestamp::now(),
                }
            })
            .collect();
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            width: Some(640),
            height: Some(480),
            framerate: Some(200.0),
            ..StreamParameters::default()
        };
        // `expect` prints the error's Debug form, so a failing run names
        // its cause rather than only that it failed.
        recorder
            .run(params, stream, CancellationToken::new())
            .await
            .expect("recorder run completes over a finite stream");

        let published = sink.parts.lock().expect("parts lock");
        let summary: Vec<(u32, bool, Duration)> = published
            .iter()
            .map(|p| (p.index, p.independent, p.duration))
            .collect();
        let independent: Vec<&MediaPart> = published.iter().filter(|p| p.independent).collect();
        assert!(
            !independent.is_empty(),
            "keyframe-aligned parts exist; published (index, independent, duration): {summary:?}"
        );
        assert!(
            independent.iter().all(|p| p.index == 0),
            "only a segment's first part can be independent, since segments \
             are cut on keyframe boundaries; published (index, independent, duration): \
             {summary:?}"
        );
        assert!(
            published.iter().any(|p| !p.independent),
            "a multi-part segment has dependent continuation parts; published \
             (index, independent, duration): {summary:?}"
        );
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
            chunk_repo(&pool),
            recordings,
            bus,
        );

        // Synthetic: 120 frames, keyframe every 10 (i.e. every ~20ms at the
        // 2ms interval), so several 60ms target segments are cut.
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
            let got = read_segment(&storage, s).await;
            assert!(!got.is_empty());
        }
    }

    /// adr/0059: the hole a reconnect leaves between two recordings is one
    /// gap, and consecutive segments of one recording leave none.
    #[tokio::test]
    async fn a_reconnect_is_one_gap_in_the_measured_footage() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let stats = falcon_core::CameraStats::new();
        let recorder = Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(100),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(32)),
        )
        .with_meter(stats.track(camera_id));
        // Two sessions of 1 s each, the second starting a minute after the
        // first did and ending now.
        let start = Timestamp::now() - jiff::SignedDuration::from_secs(61);
        for session in [0i64, 60_000] {
            let frames = (0..20i64).map(move |i| {
                let pts = Duration::from_millis(i.unsigned_abs() * 50);
                Ok(MediaFrame {
                    payload: Bytes::from_static(b"x"),
                    kind: FrameKind::Video(VideoCodec::H264),
                    pts,
                    dts: pts,
                    is_keyframe: i % 2 == 0,
                    received_at: start + jiff::SignedDuration::from_millis(session + i * 50),
                })
            });
            let stream: FrameStream = Box::pin(futures::stream::iter(frames));
            recorder
                .run(
                    StreamParameters::default(),
                    stream,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        let gaps = stats.snapshot(camera_id).unwrap().gaps;
        assert_eq!((gaps.count, gaps.open), (1, false));
        let length = gaps.total.as_secs_f64();
        assert!((length - 59.0).abs() < 0.2, "{length}");
    }

    /// S47: a mid-stream SPS change rolls over to a fresh recording — two
    /// recording rows, each with its own init segment key, segment sequences
    /// restarting at 0, and every segment's bytes present in storage. An
    /// identical SPS/PPS re-send on the second keyframe must NOT roll over.
    #[tokio::test]
    async fn sps_change_rolls_over_to_new_recording() {
        use falcon_media::Mp4SegmentMuxer;

        fn nal_header(unit_type: u8) -> u8 {
            0x60 | (unit_type & 0x1f)
        }
        fn annexb(nals: &[&[u8]]) -> Bytes {
            let mut out = Vec::new();
            for nal in nals {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(nal);
            }
            Bytes::from(out)
        }
        fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }

        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
        let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
        let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
        let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];
        let slice: &[u8] = &[nal_header(1), 0x9a, 0x00];

        // Keyframes every 100ms; the SPS flips from A to B at t=300ms; the
        // t=100ms keyframe re-sends config A identically (no rollover).
        let frames = vec![
            frame(annexb(&[sps_a, pps, idr]), true, 0),
            frame(annexb(&[slice]), false, 50),
            frame(annexb(&[sps_a, pps, idr]), true, 100),
            frame(annexb(&[slice]), false, 150),
            frame(annexb(&[sps_b, pps, idr]), true, 300),
            frame(annexb(&[slice]), false, 350),
            frame(annexb(&[sps_b, pps, idr]), true, 400),
            frame(annexb(&[slice]), false, 450),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![annexb(&[sps_a])],
            pps: vec![annexb(&[pps])],
            ..StreamParameters::default()
        };

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(80),
            max_segment_duration: Duration::from_millis(500),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            recordings.clone(),
            bus,
        );

        let last_rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let all = recordings
            .list_for_camera(camera_id, u32::MAX, 0)
            .await
            .unwrap();
        assert_eq!(all.len(), 2, "exactly one rollover: two recordings");
        let first = all.iter().find(|r| r.id != last_rid).unwrap();
        let second = all.iter().find(|r| r.id == last_rid).unwrap();

        // Each recording owns a distinct init segment.
        let init_a = first.init_storage_key.clone().expect("first init key");
        let init_b = second.init_storage_key.clone().expect("second init key");
        assert_ne!(init_a, init_b);
        for key in [&init_a, &init_b] {
            let got = storage
                .get_object(&StorageKey::new(key.clone()).unwrap(), camera_id)
                .await
                .unwrap();
            assert!(!got.is_empty(), "init {key} must have bytes");
        }

        // Both recordings hold segments; sequences restart at 0. A chunk
        // never spans a rollover, and both recordings' chunks end sealed.
        let chunks = chunk_repo(&pool);
        let mut chunk_owner = std::collections::HashMap::new();
        for rid in [first.id, second.id] {
            let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
            assert!(!segs.is_empty(), "recording {rid} must have segments");
            assert_eq!(segs.iter().map(|s| s.sequence).min(), Some(0));
            for s in &segs {
                let got = read_segment(&storage, s).await;
                assert!(!got.is_empty());
                assert_eq!(
                    *chunk_owner.entry(s.storage_key.clone()).or_insert(rid),
                    rid,
                    "chunk {} spans a rollover",
                    s.storage_key
                );
                let chunk = chunks.get(&s.storage_key).await.unwrap().unwrap();
                assert_eq!(chunk.state, ChunkState::Sealed);
            }
        }
    }

    /// Rollover start-failure must not falsify history: the old recording
    /// was honestly ended `Completed` before `RecordingRepo::start` failed,
    /// and `run`'s finalization must NOT re-end it `Failed` — a completed
    /// recording's rows and playback would otherwise be misreported over a
    /// transient DB error that struck a *different* operation.
    #[tokio::test]
    async fn rollover_start_failure_preserves_completed_status() {
        fn nal_header(unit_type: u8) -> u8 {
            0x60 | (unit_type & 0x1f)
        }
        fn annexb(nals: &[&[u8]]) -> Bytes {
            let mut out = Vec::new();
            for nal in nals {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(nal);
            }
            Bytes::from(out)
        }
        fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }

        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
        let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
        let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
        let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];

        // SPS flips at t=300 → rollover; the second `start` fails.
        let frames = vec![
            frame(annexb(&[sps_a, pps, idr]), true, 0),
            frame(annexb(&[sps_b, pps, idr]), true, 300),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![annexb(&[sps_a])],
            pps: vec![annexb(&[pps])],
            ..StreamParameters::default()
        };

        // Seed a real recordings row so the drained segment's FK insert
        // succeeds; the mocked repo replays its id for the first `start`.
        let first_recording = SqlxRecordingRepo::new(pool.clone())
            .start(camera_id, Timestamp::now())
            .await
            .unwrap()
            .id;
        let mut recordings = falcon_db::MockRecordingRepo::new();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let starts_clone = starts.clone();
        recordings.expect_start().returning(move |camera_id, at| {
            if starts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(falcon_db::Recording {
                    id: first_recording,
                    camera_id,
                    started_at: at,
                    ended_at: None,
                    status: falcon_db::RecordingStatus::Active,
                    init_storage_key: None,
                })
            } else {
                Err(falcon_db::DbError::InvalidRow {
                    entity: "recording",
                    source: "synthetic outage at rollover start".into(),
                })
            }
        });
        recordings.expect_set_init_key().returning(|_, _| Ok(()));
        let ends: Arc<parking_lot::Mutex<Vec<(RecordingId, falcon_db::RecordingStatus)>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let ends_clone = ends.clone();
        recordings.expect_end().returning(move |rid, _, status| {
            ends_clone.lock().push((rid, status));
            Ok(())
        });

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(80),
            max_segment_duration: Duration::from_millis(500),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let recorder = Recorder::new(
            cfg,
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(recordings),
            Arc::new(BroadcastEventBus::new(32)),
        );
        let result = recorder.run(params, stream, CancellationToken::new()).await;
        assert!(result.is_err(), "the rollover start failure must propagate");

        assert_eq!(
            *ends.lock(),
            vec![(first_recording, falcon_db::RecordingStatus::Completed)],
            "exactly one end, Completed — the finalization must not re-end \
             the already-completed recording as Failed"
        );
    }

    /// Rollover audio partitioning (stream/recording.md "Audio track"): the
    /// old recording's final segment carries only audio with `pts <` the
    /// rollover keyframe's; buffered audio at/past the boundary belongs to
    /// the NEW recording's first segment — the same rule every normal cut
    /// applies, previously violated by the wholesale drain.
    #[tokio::test]
    async fn rollover_partitions_audio_at_the_boundary() {
        use falcon_media::AudioCodec;

        fn nal_header(unit_type: u8) -> u8 {
            0x60 | (unit_type & 0x1f)
        }
        fn annexb(nals: &[&[u8]]) -> Bytes {
            let mut out = Vec::new();
            for nal in nals {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(nal);
            }
            Bytes::from(out)
        }
        fn video(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        fn audio(marker: &'static [u8], pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(marker),
                kind: FrameKind::Audio(AudioCodec::Pcm),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe: false,
                received_at: Timestamp::now(),
            }
        }

        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
        let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
        let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
        let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];
        let slice: &[u8] = &[nal_header(1), 0x9a, 0x00];

        // AUD2 (pts 350 >= the t=300 boundary) is buffered when the SPS-B
        // keyframe arrives: it must ride the NEW recording's first segment.
        let frames = vec![
            video(annexb(&[sps_a, pps, idr]), true, 0),
            audio(b"AUD1", 20),
            video(annexb(&[slice]), false, 50),
            audio(b"AUD2", 350),
            video(annexb(&[sps_b, pps, idr]), true, 300),
            video(annexb(&[slice]), false, 350),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![annexb(&[sps_a])],
            pps: vec![annexb(&[pps])],
            ..StreamParameters::default()
        };

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(80),
            max_segment_duration: Duration::from_millis(500),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            // Concat muxer: segment bytes are the frame payloads verbatim,
            // so audio placement is directly observable.
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            recordings.clone(),
            Arc::new(BroadcastEventBus::new(32)),
        );
        let last_rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let all = recordings
            .list_for_camera(camera_id, u32::MAX, 0)
            .await
            .unwrap();
        assert_eq!(all.len(), 2, "exactly one rollover: two recordings");
        let old = all.iter().find(|r| r.id != last_rid).unwrap();

        let recording_bytes = |rid| {
            let segments = segments.clone();
            let storage = storage.clone();
            async move {
                let mut bytes = Vec::new();
                for s in segments.list_for_recording(rid, u32::MAX, 0).await.unwrap() {
                    bytes.extend_from_slice(&read_segment(&storage, &s).await);
                }
                bytes
            }
        };
        let contains =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

        let old_bytes = recording_bytes(old.id).await;
        let new_bytes = recording_bytes(last_rid).await;
        assert!(
            contains(&old_bytes, b"AUD1"),
            "pre-boundary audio rides the old recording"
        );
        assert!(
            !contains(&old_bytes, b"AUD2"),
            "audio at/past the rollover boundary must NOT leak into the old \
             recording's final segment"
        );
        assert!(
            contains(&new_bytes, b"AUD2"),
            "post-boundary audio belongs to the new recording's first segment"
        );
    }

    /// S60: the rollover comparison is codec-symmetric — on an H.265 stream a
    /// mid-stream VPS change (SPS/PPS unchanged) rolls over to a fresh
    /// recording, and identical VPS/SPS/PPS re-sends never do. Runs the
    /// production `Mp4SegmentMuxer` (hvcC init construction, S61) with full
    /// parity to the H.264 sibling above: two recordings, distinct init
    /// segment keys with real bytes, sequences restarting at 0.
    #[tokio::test]
    async fn h265_vps_change_rolls_over_to_new_recording() {
        use falcon_media::Mp4SegmentMuxer;

        fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H265),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        fn annexb(nals: &[&[u8]]) -> Bytes {
            let mut out = Vec::new();
            for nal in nals {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(nal);
            }
            Bytes::from(out)
        }

        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let vps_a = falcon_media::fixtures::h265::VPS;
        let mut vps_b = vps_a;
        vps_b[23] ^= 0x10;
        let sps = falcon_media::fixtures::h265::SPS;
        let pps = falcon_media::fixtures::h265::PPS;
        let idr = falcon_media::fixtures::h265::IDR_HEAD;
        let trail: &[u8] = &[0x02, 0x01, 0x9a];

        let frames = vec![
            frame(annexb(&[&vps_a, &sps, &pps, &idr]), true, 0),
            frame(annexb(&[trail]), false, 50),
            // Identical re-send: must NOT roll over.
            frame(annexb(&[&vps_a, &sps, &pps, &idr]), true, 100),
            frame(annexb(&[trail]), false, 150),
            // VPS flips a byte: rollover.
            frame(annexb(&[&vps_b, &sps, &pps, &idr]), true, 300),
            frame(annexb(&[trail]), false, 350),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

        let params = StreamParameters {
            video_codec: Some(VideoCodec::H265),
            vps: vec![annexb(&[&vps_a])],
            sps: vec![annexb(&[&sps])],
            pps: vec![annexb(&[&pps])],
            ..StreamParameters::default()
        };

        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(80),
            max_segment_duration: Duration::from_millis(500),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            recordings.clone(),
            bus,
        );

        recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let all = recordings
            .list_for_camera(camera_id, u32::MAX, 0)
            .await
            .unwrap();
        assert_eq!(all.len(), 2, "exactly one rollover: two recordings");

        // Each recording owns a distinct init segment with real bytes
        // (parity with the H.264 sibling: one init per recording).
        let init_keys: Vec<String> = all
            .iter()
            // Every recording must carry an init key (asserted via unwrap —
            // the tests module allows it).
            .map(|r| r.init_storage_key.clone().unwrap())
            .collect();
        assert_ne!(init_keys[0], init_keys[1]);
        for key in &init_keys {
            let got = storage
                .get_object(&StorageKey::new(key.clone()).unwrap(), camera_id)
                .await
                .unwrap();
            assert!(!got.is_empty(), "init {key} must have bytes");
        }

        // Both recordings hold segments; sequences restart at 0.
        for rid in all.iter().map(|r| r.id) {
            let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
            assert!(!segs.is_empty(), "recording {rid} must have segments");
            assert_eq!(segs.iter().map(|s| s.sequence).min(), Some(0));
        }
    }

    /// S67: audio frames on the stream ride into the muxed segments as a
    /// second traf, never influence cuts, and the recording completes
    /// normally. Audio arriving while no segment is open is dropped, not
    /// leaked into the next recording.
    #[tokio::test]
    async fn audio_frames_ride_into_segments() {
        use falcon_media::Mp4SegmentMuxer;
        use falcon_media::{AudioCodec, AudioParameters, PcmLaw};

        fn video(payload: &[u8], is_keyframe: bool, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload: Bytes::copy_from_slice(payload),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        fn audio(byte: u8, pts_ms: u64) -> MediaFrame {
            MediaFrame {
                payload: Bytes::copy_from_slice(&[byte, byte]),
                kind: FrameKind::Audio(AudioCodec::Pcm),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe: false,
                received_at: Timestamp::now(),
            }
        }

        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let idr: &[u8] = &[0, 0, 0, 1, 0x65, 0x88];
        let inter: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a];

        // Audio at t=0 arrives BEFORE any video: dropped (no open segment).
        // Keyframes at 0/100/200 ms with a 80 ms target cut at each keyframe.
        let frames = vec![
            audio(0x01, 0),
            video(idr, true, 0),
            audio(0x02, 20),
            video(inter, false, 50),
            audio(0x03, 90),
            video(idr, true, 100),
            audio(0x04, 120),
            video(inter, false, 150),
            video(idr, true, 200),
        ];
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            audio: Some(AudioParameters {
                codec: AudioCodec::Pcm,
                sample_rate: 8_000,
                channels: 1,
                audio_specific_config: Bytes::new(),
                frame_length: None,
                law: Some(PcmLaw::Ulaw),
            }),
            ..StreamParameters::default()
        };
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(80),
            max_segment_duration: Duration::from_millis(500),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let recorder = Recorder::new(
            cfg,
            storage.clone(),
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunk_repo(&pool),
            recordings,
            Arc::new(BroadcastEventBus::new(32)),
        );
        let rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        assert!(segs.len() >= 2, "expected at least two segments");
        let count_traf = |bytes: &[u8]| bytes.windows(4).filter(|w| w == b"traf").count();
        let mut audio_trafs = 0usize;
        for s in &segs {
            let got = read_segment(&storage, s).await;
            let trafs = count_traf(&got);
            assert!((1..=2).contains(&trafs), "1 or 2 trafs, got {trafs}");
            if trafs == 2 {
                audio_trafs += 1;
            }
        }
        assert!(
            audio_trafs >= 2,
            "audio frames must ride into the segments they belong to"
        );
    }

    /// An error escaping the frame loop (here: the motion gate, recording.md
    /// D5) must still finalize the recording row as `Failed`. A recording
    /// leaked `active` would claim the camera is recording forever, and its
    /// last chunk would be sealed by the chunk sweep, not the recording's
    /// end.
    #[tokio::test]
    async fn motion_gate_error_ends_recording_as_failed() {
        let camera_id = CameraId::new();
        let (pool, storage) = setup(camera_id).await;
        let cfg = RecorderConfig::defaults_for_camera(camera_id);
        /// A gate whose every verdict is an error.
        struct FailingGate;
        #[async_trait::async_trait]
        impl MotionGate for FailingGate {
            async fn decide(
                &self,
                _frame: &MediaFrame,
            ) -> Result<MotionDecision, falcon_media::StreamError> {
                Err(falcon_media::StreamError::Ingest(
                    "synthetic gate failure".into(),
                ))
            }
            fn name(&self) -> &'static str {
                "failing"
            }
        }
        let motion = FailingGate;
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let recorder = Recorder::new(
            cfg,
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(motion),
            segments,
            chunk_repo(&pool),
            recordings.clone(),
            Arc::new(BroadcastEventBus::new(32)),
        );
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(1))
            .with_total_frames(10);
        let (params, stream) = ingest.start().await.unwrap();
        let result = recorder.run(params, stream, CancellationToken::new()).await;
        assert!(result.is_err(), "gate failure must propagate");

        let all = recordings
            .list_for_camera(camera_id, u32::MAX, 0)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let rec = &all[0];
        assert_eq!(
            rec.status,
            falcon_db::RecordingStatus::Failed,
            "recording must not be leaked as active"
        );
        assert!(rec.ended_at.is_some(), "ended_at must be set");
    }

    /// A storage `put` failure while sealing the recording's chunk must
    /// likewise end the recording (`Failed`), not leak it `active`. The
    /// chunk stays open, for boot recovery to upload.
    #[tokio::test]
    async fn storage_put_failure_ends_recording_as_failed() {
        use falcon_storage::MockStorage;

        let camera_id = CameraId::new();
        let (pool, _) = setup(camera_id).await;
        // Init upload succeeds; every chunk upload fails.
        let mut storage = MockStorage::new();
        storage.expect_put().returning(|key, _, _| {
            if key.as_str().ends_with("/init.m4s") {
                Ok(())
            } else {
                Err(falcon_storage::StorageError::Backend {
                    backend: "mock".into(),
                    source: falcon_storage::BackendError::Io(std::io::Error::other(
                        "synthetic put failure",
                    )),
                })
            }
        });
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(20),
            max_segment_duration: Duration::from_millis(100),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let chunks = chunk_repo(&pool);
        let recorder = Recorder::new(
            cfg,
            Arc::new(ChunkStore::new(Arc::new(storage), Spool::memory())),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments,
            chunks.clone(),
            recordings.clone(),
            Arc::new(BroadcastEventBus::new(32)),
        );
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(5)
            .with_total_frames(200);
        let (params, stream) = ingest.start().await.unwrap();
        let result = recorder.run(params, stream, CancellationToken::new()).await;
        assert!(result.is_err(), "storage failure must propagate");

        let all = recordings
            .list_for_camera(camera_id, u32::MAX, 0)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, falcon_db::RecordingStatus::Failed);
        assert!(all[0].ended_at.is_some());
        assert_eq!(
            chunks.list_open(10).await.unwrap().len(),
            1,
            "the unsealed chunk is left open for recovery"
        );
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
        let recorder = Recorder::new(
            cfg,
            storage,
            muxer,
            motion,
            segments,
            chunk_repo(&pool),
            recordings,
            bus,
        );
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
        // Bound the whole run so a cancellation regression FAILS the test
        // instead of wedging it (the synthetic stream would otherwise feed
        // 10k frames for ~50s).
        // The timeout Err means the recorder did not return promptly.
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            recorder.run(params, stream, cancel),
        )
        .await
        .unwrap()
        .unwrap();
    }

    /// A gate that sees motion only in frames whose PTS falls in `[from, to)`.
    struct WindowGate {
        from: Duration,
        to: Duration,
    }

    #[async_trait::async_trait]
    impl MotionGate for WindowGate {
        async fn decide(
            &self,
            frame: &MediaFrame,
        ) -> Result<MotionDecision, falcon_media::StreamError> {
            Ok(if (self.from..self.to).contains(&frame.pts) {
                MotionDecision::Record
            } else {
                MotionDecision::Skip
            })
        }
        fn name(&self) -> &'static str {
            "window"
        }
    }

    /// adr/0044: the gate's verdict never drops a frame. Every frame is
    /// recorded, and only the chunks holding frames with motion are sealed
    /// as having motion, for retention to judge later.
    #[tokio::test]
    async fn the_gate_marks_chunks_and_drops_no_frame() {
        let camera_id = CameraId::new();
        let (pool, media) = setup(camera_id).await;
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(40),
            max_segment_duration: Duration::from_millis(200),
            chunk_duration: Duration::from_millis(200),
            ..RecorderConfig::defaults_for_camera(camera_id)
        };
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let chunks = chunk_repo(&pool);
        let recorder = Recorder::new(
            cfg,
            media,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(WindowGate {
                from: Duration::from_millis(800),
                to: Duration::from_millis(900),
            }),
            segments.clone(),
            chunks.clone(),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(64)),
        );
        // 2 s of media: 10 ms frames, a keyframe every 40 ms.
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(10))
            .with_keyframe_every(4)
            .with_total_frames(200);
        let (params, stream) = ingest.start().await.unwrap();
        let rid = recorder
            .run(params, stream, CancellationToken::new())
            .await
            .unwrap();

        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        let recorded: f64 = segs.iter().map(|s| s.duration_seconds).sum();
        assert!(
            recorded >= 1.95,
            "every frame is recorded, motion or not: {recorded}s of 2s"
        );

        let mut keys: Vec<&str> = segs.iter().map(|s| s.storage_key.as_str()).collect();
        keys.dedup();
        let mut with_motion = Vec::new();
        for key in &keys {
            let chunk = chunks.get(key).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
            if chunk.motion {
                with_motion.push(chunk);
            }
        }
        assert!(
            !with_motion.is_empty() && with_motion.len() < keys.len(),
            "only the chunks holding the motion are marked: {} of {}",
            with_motion.len(),
            keys.len()
        );
        // Every marked chunk holds a fragment of the motion window: frame
        // `n` has PTS `n * 10 ms` (media time, never wall-clock) and a
        // segment is 4 frames, so motion at 800-900 ms falls in segments
        // 19 to 23 however late the host delivers each frame.
        for chunk in &with_motion {
            let held: Vec<_> = segs
                .iter()
                .filter(|s| s.storage_key == chunk.storage_key)
                .collect();
            let first = held.first().unwrap().sequence;
            let last = held.last().unwrap().sequence;
            assert!(
                first <= 23 && last >= 19,
                "{} holds segments {first}..={last}",
                chunk.storage_key
            );
        }
    }

    /// A cut carries the motion of the frames it holds, never of the frame
    /// that triggered it, which opens the next part.
    #[test]
    fn a_cut_carries_the_motion_of_its_own_frames() {
        fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
            MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts: Duration::from_millis(pts_ms),
                dts: Duration::from_millis(pts_ms),
                is_keyframe,
                received_at: Timestamp::now(),
            }
        }
        let cfg = RecorderConfig {
            target_segment_duration: Duration::from_millis(40),
            ..RecorderConfig::defaults_for_camera(CameraId::new())
        };
        let mut buffer = SegmentBuffer::new(&cfg);
        // Segment 0: frames 0..40 ms, motion on the 20 ms frame.
        for (pts, motion) in [(0, false), (10, false), (20, true), (30, false)] {
            assert!(buffer.push(video(pts, pts == 0), motion).is_none());
        }
        // The 40 ms keyframe cuts segment 0 and opens segment 1 with motion.
        let cut = buffer.push(video(40, true), true).unwrap();
        assert!(cut.motion, "segment 0 held the 20 ms frame's motion");
        for pts in [50, 60, 70] {
            assert!(buffer.push(video(pts, false), false).is_none());
        }
        let cut = buffer.push(video(80, true), false).unwrap();
        assert!(cut.motion, "segment 1 opened on the motion frame");
        let tail = buffer.drain().unwrap();
        assert!(!tail.motion, "segment 2 saw no motion");
    }
}
