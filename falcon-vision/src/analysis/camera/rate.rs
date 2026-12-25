//! Shedding analysis rate while results stay late (adr/0062).

use std::time::{Duration, Instant};

use falcon_core::AnalysisRate;
use jiff::Timestamp;
use metrics::gauge;
use tracing::{info, warn};

use super::state::State;
use super::{CAUSE_ANALYSIS_RATE, CameraAnalyzer};

impl CameraAnalyzer {
    /// How long ago ingest received something, by the pipeline's clock.
    pub(super) fn lag_since(&self, received_at: Timestamp) -> Duration {
        let lag = self.outputs.clock.now().duration_since(received_at);
        Duration::try_from(lag).unwrap_or(Duration::ZERO)
    }

    /// Lower or restore the analysis rate as this camera's lag asks
    /// (adr/0062).
    pub(super) fn adjust_rate(&self, state: &mut State) {
        let waiting = state
            .inflight
            .as_ref()
            .map(|inflight| self.lag_since(inflight.received_at));
        if !state.shedder.tick(Instant::now(), waiting) {
            return;
        }
        let rate = state.shedder.rate();
        let fps = rate.fps;
        state.sampler.set_fps(fps);
        // An excluded camera is analysed at no rate, whatever is judged here.
        if !state.codec_excluded {
            self.report_rate(Some(rate));
        }
        let configured = self.config.analysis_fps;
        if rate.shed_steps == 0 {
            info!(camera_id = %self.camera_id, fps, "analysis rate restored");
            self.recover_rate("analysis is back at the configured rate");
        } else {
            let threshold = self.config.shedding.lag_threshold;
            warn!(camera_id = %self.camera_id, fps, configured, ?threshold,
                "analysing fewer frames than configured, as results came later than \
                 detection.analysis_lag_threshold; recording is unaffected");
            self.health.degrade_cause(
                CAUSE_ANALYSIS_RATE,
                format!(
                    "analysis lag stayed over {threshold:?} \
                     (detection.analysis_lag_threshold); analysing below the configured \
                     {configured} fps until it recovers"
                ),
            );
        }
    }

    /// `None` while the camera is excluded for its codec and once the
    /// analyzer stopped, which the gauges read as 0.
    pub(super) fn report_rate(&self, rate: Option<AnalysisRate>) {
        if let Some(meter) = &self.meter {
            meter.analysis_rate(rate);
        }
        let (fps, steps) = rate.map_or((0.0, 0), |r| (r.fps, r.shed_steps));
        let camera = self.camera_id.to_string();
        gauge!("falcon_vision_analysis_fps", "camera" => camera.clone()).set(f64::from(fps));
        gauge!("falcon_vision_analysis_shed_steps", "camera" => camera).set(f64::from(steps));
    }

    pub(super) fn recover_rate(&self, detail: &str) {
        self.health.recover_cause(CAUSE_ANALYSIS_RATE, detail);
    }
}
