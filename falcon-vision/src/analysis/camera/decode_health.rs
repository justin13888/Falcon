//! Reporting a stream that cannot be decoded, and its recovery.

use metrics::counter;

use super::state::State;
use super::{CAUSE_VIDEO_DECODE, CameraAnalyzer};

impl CameraAnalyzer {
    pub(super) fn note_decode_failure(&self, state: &mut State) {
        counter!("falcon_cv_decode_failures_total", "camera" => self.camera_id.to_string())
            .increment(1);
        state.decode_failures = state.decode_failures.saturating_add(1);
        let threshold = self.config.decode_failure_threshold;
        if threshold > 0 && state.decode_failures == threshold {
            self.health.degrade_cause(
                CAUSE_VIDEO_DECODE,
                format!("{threshold} consecutive analysis-stream decode failures"),
            );
        }
    }

    pub(super) fn note_decode_success(&self, state: &mut State) {
        let failures = std::mem::take(&mut state.decode_failures);
        let threshold = self.config.decode_failure_threshold;
        if threshold > 0 && failures >= threshold {
            self.health.recover_cause(
                CAUSE_VIDEO_DECODE,
                format!("analysis stream decoded after {failures} failures"),
            );
        }
    }
}
