//! Shedding analysis rate while results stay late (adr/0062).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use falcon_core::{AnalysisRate, CameraId, CameraMeter};
use jiff::Timestamp;
use metrics::gauge;
use parking_lot::Mutex;
use tracing::{info, warn};

use super::state::State;
use super::{CAUSE_ANALYSIS_RATE, CameraAnalyzer};

/// Whose rate each camera's gauges carry. The gauges are the process's, one
/// set to a camera, so this is too.
static REPORTING: LazyLock<Mutex<HashMap<CameraId, Arc<()>>>> = LazyLock::new(Mutex::default);

/// What one analyzer reports of its camera's analysis rate, to the meter and
/// the gauges. Dropping it reports no rate, so an analyzer that panics or is
/// aborted leaves none behind.
///
/// The newest claim on a camera is the only one heard: an analyzer that
/// outlived its chain's drain deadline cannot touch its replacement's rate.
pub(super) struct RateReport {
    camera_id: CameraId,
    meter: Option<Arc<CameraMeter>>,
    claim: Arc<()>,
}

impl RateReport {
    pub(super) fn claim(camera_id: CameraId, meter: Option<Arc<CameraMeter>>) -> Self {
        let claim = Arc::new(());
        REPORTING.lock().insert(camera_id, claim.clone());
        Self {
            camera_id,
            meter,
            claim,
        }
    }

    /// `None` while the camera is excluded for its codec and once the
    /// analyzer stopped, which the gauges read as 0.
    pub(super) fn report(&self, rate: Option<AnalysisRate>) {
        // Held while reporting, so that no newer claim comes in between.
        let reporting = REPORTING.lock();
        if self.is_newest(&reporting) {
            self.set(rate);
        }
    }

    fn is_newest(&self, reporting: &HashMap<CameraId, Arc<()>>) -> bool {
        reporting
            .get(&self.camera_id)
            .is_some_and(|newest| Arc::ptr_eq(newest, &self.claim))
    }

    fn set(&self, rate: Option<AnalysisRate>) {
        if let Some(meter) = &self.meter {
            meter.analysis_rate(rate);
        }
        let (fps, steps) = rate.map_or((0.0, 0), |r| (r.fps, r.shed_steps));
        let camera = self.camera_id.to_string();
        gauge!("falcon_vision_analysis_fps", "camera" => camera.clone()).set(f64::from(fps));
        gauge!("falcon_vision_analysis_shed_steps", "camera" => camera).set(f64::from(steps));
    }
}

impl Drop for RateReport {
    fn drop(&mut self) {
        let mut reporting = REPORTING.lock();
        if self.is_newest(&reporting) {
            self.set(None);
            reporting.remove(&self.camera_id);
        }
    }
}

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
            state.rate.report(Some(rate));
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

    pub(super) fn recover_rate(&self, detail: &str) {
        self.health.recover_cause(CAUSE_ANALYSIS_RATE, detail);
    }
}
