//! Reporting a camera whose keyframes cannot be decoded, and its recovery.

use falcon_core::CameraId;
use metrics::counter;
use tracing::warn;

use super::{CAUSE_CODEC, CAUSE_VIDEO_DECODE, DetectionScheduler};
use crate::decoder::KeyframeCodec;

impl DetectionScheduler {
    /// Codec gate (cv/pipeline.md "Codec capability", D7): a keyframe whose
    /// codec the active backend cannot decode at all. NOT a decode failure —
    /// it never reaches the decoder, never counts toward
    /// `detection.decode_failure_threshold`, and never increments
    /// `falcon_cv_keyframe_errors_total`. The first such keyframe excludes
    /// the camera loudly: one `WARN` naming the camera, the codec, the
    /// backend, and the remedy, plus a single `cv:camera:{id}` degradation.
    /// Every subsequent keyframe is skipped silently and only counted
    /// (`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`).
    pub(super) fn note_unsupported_codec(&self, camera_id: CameraId, codec: KeyframeCodec) {
        counter!("falcon_cv_unsupported_codec_keyframes_total",
            "camera" => camera_id.to_string(),
            "codec" => codec.as_str())
        .increment(1);
        if !self.codec_exclusions.lock().insert(camera_id) {
            // Already excluded: silent skip — one WARN per camera, never a
            // per-keyframe storm.
            return;
        }
        let backend = self.decoder.name();
        warn!(
            camera_id = %camera_id,
            codec = codec.as_str(),
            backend,
            "camera excluded from CV analysis: the active decode backend cannot decode this \
             codec. The camera still records and streams (passthrough is codec-agnostic), but \
             it will produce no detections or face matches; a motion-mode camera's gate, \
             starved of analysis, fails open and marks every chunk as motion rather than none \
             (stream/recording.md D11 fail-open latch). Remedy: configure the camera's stream \
             as H.264, the only codec analysis decodes (adr/0013)"
        );
        self.camera_health(camera_id).degrade_cause(
            CAUSE_CODEC,
            format!(
                "keyframe codec {codec} is unsupported by decode backend `{backend}`; camera \
                 excluded from CV analysis — analysis needs an H.264 stream (adr/0013)"
            ),
        );
    }

    /// A supported-codec keyframe arrived for `camera_id`: if the camera was
    /// excluded by the codec gate (e.g. it was since reconfigured from
    /// H.265 to H.264), recover its `cv:camera:{id}` component and resume
    /// analysis. The active backend never changes in-process (A5), so this
    /// is the only in-process path out of an exclusion.
    pub(super) fn note_codec_supported(&self, camera_id: CameraId) {
        if self.codec_exclusions.lock().remove(&camera_id) {
            // Clears only the codec cause: if the decode-failure cause still
            // holds on the shared signal, the component stays Degraded
            // (core/event-bus.md `HealthSignal` cause aggregation).
            self.camera_health(camera_id).recover_cause(
                CAUSE_CODEC,
                "camera now delivers a codec the active decode backend supports; \
                 CV analysis resumed",
            );
        }
    }

    /// Record a keyframe-decode failure for `camera_id`; at
    /// `decode_failure_threshold` consecutive failures the camera's
    /// `cv:camera:{id}` component degrades (edge-triggered, so a stuck
    /// camera produces one event, not one per keyframe).
    pub(super) fn note_decode_failure(&self, camera_id: CameraId) {
        counter!("falcon_cv_decode_failures_total",
            "camera" => camera_id.to_string())
        .increment(1);
        let threshold = self.config.decode_failure_threshold;
        if threshold == 0 {
            return;
        }
        let failures = {
            let mut guard = self.decode_health.lock();
            let entry = guard.entry(camera_id).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if failures >= threshold {
            self.camera_health(camera_id).degrade_cause(
                CAUSE_VIDEO_DECODE,
                format!(
                    "{failures} consecutive keyframe decode failures — check camera codec / \
                     stream health (detection.decode_failure_threshold = {threshold})"
                ),
            );
        }
    }

    /// Record a successful decode: reset the consecutive counter and clear
    /// the decode-failure cause on the shared `cv:camera:{id}` signal (the
    /// component recovers only once no other cause holds it Degraded).
    pub(super) fn note_decode_success(&self, camera_id: CameraId) {
        let failures = {
            let mut guard = self.decode_health.lock();
            match guard.get_mut(&camera_id) {
                Some(entry) => Some(std::mem::take(entry)),
                None => None,
            }
        };
        if let Some(failures) = failures {
            self.camera_health(camera_id).recover_cause(
                CAUSE_VIDEO_DECODE,
                format!("keyframe decoded after {failures} failures"),
            );
        }
    }
}
