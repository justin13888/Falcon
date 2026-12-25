//! One keyframe's path: decode, detect, emit.

use std::time::{Duration, Instant};

use falcon_core::{CameraId, DetectionEvent, DetectionEventRow, Event, EventId, EventPayload};
use jiff::Timestamp;
use metrics::{counter, histogram};
use tracing::{debug, instrument, warn};

use super::{DetectionScheduler, SchedulerKeyframe};
use crate::deferred::DeferredWrite;
use crate::detector::Detection;
use crate::error::CvError;

impl DetectionScheduler {
    /// Sampling throttle (cv/pipeline.md Design step 3): drop from
    /// *inference* a keyframe that arrives within `sample_interval` of the
    /// last inferred keyframe for the same camera. Runs AFTER decode and
    /// after the motion sink — it gates inference only ([stream/keyframes]
    /// "Two consumers"). Returns `true` and records `now` as the new
    /// last-inferred time when the keyframe should run inference; returns
    /// `false` (leaving the map untouched) when it should be skipped. A
    /// skipped keyframe never advances the window, so a steady stream is
    /// sampled at roughly one keyframe per `sample_interval` per camera.
    fn should_process(&self, camera_id: CameraId, now: Timestamp) -> bool {
        if self.config.sample_interval.is_zero() {
            return true;
        }
        let mut guard = self.last_processed.lock();
        match guard.get(&camera_id).copied() {
            // Full-Duration precision: `as_millis()` truncation used to zero
            // out sub-millisecond intervals and silently disable the
            // throttle; only exactly 0 disables it (cv/pipeline.md). A
            // backward wall-clock step (negative elapsed) clamps to zero and
            // is treated as "too soon", matching the previous behavior.
            Some(last)
                if Duration::try_from(now.duration_since(last)).unwrap_or(Duration::ZERO)
                    < self.config.sample_interval =>
            {
                false
            }
            _ => {
                guard.insert(camera_id, now);
                true
            }
        }
    }

    #[instrument(skip(self, kf), fields(camera_id = %kf.camera_id, bytes = kf.payload.len()))]
    pub(super) async fn handle_one(&self, kf: &SchedulerKeyframe) -> Result<(), CvError> {
        let started = std::time::Instant::now();
        // Codec gate (cv/pipeline.md "Codec capability", D7) — ahead of
        // decode: a codec the backend cannot decode at all is a deployment
        // property (H.265 camera on the CPU backend), not a per-keyframe
        // failure. Excluded loudly once, then skipped silently; returning
        // Ok keeps it out of every failure counter.
        if !self.decoder.supports(kf.codec) {
            self.note_unsupported_codec(kf.camera_id, kf.codec);
            return Ok(());
        }
        self.note_codec_supported(kf.camera_id);
        // Decode-then-throttle (cv/pipeline.md Design, [stream/keyframes]
        // "Two consumers"): EVERY keyframe is decoded exactly once, the
        // image is handed to the motion sink unconditionally, and only then
        // does the sampling throttle gate inference. Throttling before the
        // decode would starve the motion gate of the keyframes between
        // samples — invisible at 0.5-1 Hz keyframe rates, motion-missing on
        // short-GOP cameras.
        let image = match self.decoder.decode(&kf.payload).await {
            Ok(image) => {
                self.note_decode_success(kf.camera_id);
                image
            }
            Err(e) => {
                self.note_decode_failure(kf.camera_id);
                return Err(e);
            }
        };
        if let Some(sink) = &self.motion_sink {
            sink.keyframe_decoded(kf.camera_id, kf.pts, &image);
        }
        // Sampling throttle: gates inference only, never decode and never
        // the motion sink above.
        if !self.should_process(kf.camera_id, self.clock.now()) {
            debug!(camera_id = %kf.camera_id, "keyframe dropped from inference by sampling throttle");
            return Ok(());
        }
        let detect_started = std::time::Instant::now();
        let detections = self.detector.detect(image.clone()).await?;
        histogram!("falcon_cv_detect_seconds", "detector" => self.detector.name())
            .record(detect_started.elapsed().as_secs_f64());
        self.emit_detections(kf.camera_id, detections).await?;
        if self.config.face_enabled {
            if let Err(e) = self.run_face_pipeline(kf.camera_id, image).await {
                warn!(error = %e, "face pipeline failed for keyframe");
            }
        }
        histogram!("falcon_cv_keyframe_total_seconds").record(started.elapsed().as_secs_f64());
        counter!("falcon_cv_keyframes_processed_total").increment(1);
        Ok(())
    }

    async fn emit_detections(
        &self,
        camera_id: CameraId,
        detections: Vec<Detection>,
    ) -> Result<(), CvError> {
        for det in detections {
            if det.confidence < self.config.min_confidence {
                continue;
            }
            let key = (camera_id, det.label.clone());
            let now = Instant::now();
            let should_emit = {
                let guard = self.last_emit.lock();
                !matches!(
                    guard.get(&key).copied(),
                    Some(last) if now.duration_since(last) < self.config.event_debounce
                )
            };
            if !should_emit {
                continue;
            }
            // Read the position once and use it for BOTH the row and the
            // published envelope, so a segment cut landing between the two
            // cannot make a subscriber and the database disagree about which
            // footage the same event id refers to.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = DetectionEventRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                segment_id,
                occurred_at: self.clock.now(),
                label: det.label.clone(),
                confidence: det.confidence,
                bbox: det.bbox.as_array(),
                acknowledged_at: None,
                // The keyframe pipeline groups no review items (adr/0038).
                review_item_id: None,
                plate: None,
            };
            if let Err(e) = self.sink.insert_detection(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "detection insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::Detection(row.clone()));
                    }
                    // Nothing persisted, nothing published: the debounce is
                    // NOT armed, so the next detection is not suppressed.
                    None => return Err(e.into()),
                }
            }
            // Arm the debounce only now — after the row was persisted (or
            // enqueued for deferred retry, which still publishes below). The
            // `last_emit` entry records the last EMISSION (cv/pipeline.md
            // step 6), so a failed, unqueued insert must not arm it.
            self.last_emit.lock().insert(key, now);
            // Publish the envelope with the persisted row's identity so a
            // subscriber's Event.id matches the DB row (correlation /
            // acknowledgeDetection). See api/graphql.md. The event publishes
            // even when the row was deferred: alert timeliness beats
            // row/event consistency — `acknowledgeDetection` may transiently
            // 404 until the deferred row flushes (cv/pipeline.md Decision).
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::DetectionEvent(DetectionEvent {
                    camera_id,
                    recording_id,
                    segment_id,
                    label: det.label.clone(),
                    confidence: det.confidence,
                    bbox: det.bbox.as_array(),
                    review_item_id: None,
                }),
            ));
            counter!("falcon_cv_detection_events_total",
                "label" => det.label.clone())
            .increment(1);
        }
        Ok(())
    }
}
