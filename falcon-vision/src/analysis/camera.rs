//! One camera's analysis: decode, sample, find motion, infer, track,
//! report (adr/0011-cpu-only-analysis.pkl).
//!
//! The analyzer is an async task fed access units through an
//! [`AnalysisFeed`]. It decodes every access unit with one persistent
//! decoder on a blocking thread, keeps the frames the sampler admits, and
//! runs motion analysis on each. A frame with motion, or with a tracked
//! object to look for, submits its region crops to the shared
//! [`InferenceScheduler`]; while that request is out, later frames still
//! update the motion background but are not inferred, so a saturated pool
//! costs this camera analysis rate, never memory. While results stay late the
//! sampler's rate itself is stepped down, and back up once they are prompt
//! (adr/0062); only analysis is shed, never recording. Each result updates the
//! tracker; every confirmed track matched is offered to the camera's review
//! item with the zones it counts in (adr/0047), which leaves out a stationary
//! one that was only re-checked (adr/0059), a newly confirmed track becomes
//! one detection event under that item, and confirmed `person` tracks are
//! offered to the face stack, which looks at them in a task of its own and
//! holds nothing here up (adr/0074). Confirmed vehicle tracks are offered to
//! the plate reader in the same way (adr/0080).
//!
//! Every decoded frame has the camera's masks applied first, so masked
//! pixels reach neither motion, inference, the face stack nor the plate
//! reader (adr/0047), nor the still frames cut from what was decoded anyway (adr/0065).
//!
//! How much of each frame moved, and which objects were active in it, is
//! gathered into the camera's motion-activity series (adr/0070).
//!
//! A camera whose motion source is its own ONVIF detector (adr/0035)
//! decodes only while that detector reports motion, resuming at a
//! keyframe, and infers on whole-frame tiles instead of luma regions.

mod decode_health;
mod frames;
mod rate;
mod state;
mod writes;

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, CameraMeter, HealthRegistry, HealthSignal, MaskConfig, ZoneConfig};
use jiff::Timestamp;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::decode::{SubstreamDecoder, decode_blocking};
use super::device_motion::AnalysisMotion;
use super::emit::AnalysisOutputs;
use super::faces::FaceStack;
use super::feed::AnalysisAccessUnit;
use super::inference::InferenceScheduler;
use super::plates::PlateStack;
use super::regions::MotionRegionConfig;
use super::shedding::SheddingConfig;
use super::tracker::TrackerConfig;
use crate::decoder::KeyframeCodec;

use state::{State, Step};

/// Tuning for one camera's analysis.
#[derive(Debug, Clone)]
pub struct CameraAnalyzerConfig {
    pub analysis_fps: f32,
    /// When that rate is lowered because results come late (adr/0062).
    pub shedding: SheddingConfig,
    pub regions: MotionRegionConfig,
    pub tracker: TrackerConfig,
    /// Per-label debounce on reported tracks.
    pub event_debounce: Duration,
    /// Faces looked for on confirmed `person` tracks, when present.
    pub faces: Option<FaceStack>,
    /// Licence plates read on confirmed vehicle tracks, when present
    /// (adr/0080).
    pub plates: Option<PlateStack>,
    /// Consecutive decode failures before `cv:camera:{id}` degrades; `0`
    /// never degrades.
    pub decode_failure_threshold: u32,
    /// What triggers inference (adr/0035).
    pub motion: AnalysisMotion,
    /// Regions of the frame analysis never sees (adr/0047).
    pub masks: Vec<MaskConfig>,
    /// The camera's zones, whose object filters decide which review items
    /// are alerts (adr/0047).
    pub zones: Vec<ZoneConfig>,
    /// Quiet time after which a review item closes (adr/0047).
    pub review_gap: Duration,
}

/// How often an open review item is checked for having gone quiet.
const REVIEW_TICK: Duration = Duration::from_secs(1);

/// Review rows whose write failed, kept for the next tick. Bounded: during
/// a long outage the oldest are dropped, loudly.
const MAX_PENDING_REVIEWS: usize = 32;

/// Cause keys on the shared `cv:camera:{id}` health component.
const CAUSE_VIDEO_DECODE: &str = "video-decode";
const CAUSE_CODEC: &str = "codec";
const CAUSE_ANALYSIS_RATE: &str = "analysis-rate";

/// One camera's analysis task.
pub struct CameraAnalyzer {
    camera_id: CameraId,
    config: CameraAnalyzerConfig,
    scheduler: Arc<InferenceScheduler>,
    outputs: AnalysisOutputs,
    health: Arc<HealthSignal>,
    meter: Option<Arc<CameraMeter>>,
}

impl std::fmt::Debug for CameraAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraAnalyzer")
            .field("camera_id", &self.camera_id)
            .finish_non_exhaustive()
    }
}

impl CameraAnalyzer {
    #[must_use]
    pub fn new(
        camera_id: CameraId,
        config: CameraAnalyzerConfig,
        scheduler: Arc<InferenceScheduler>,
        outputs: AnalysisOutputs,
        health: &HealthRegistry,
    ) -> Self {
        Self {
            camera_id,
            config,
            scheduler,
            outputs,
            health: health.component(format!("cv:camera:{camera_id}")),
            meter: None,
        }
    }

    /// Report decoder lag, inference latency and the analysis rate to the
    /// camera's meter (adr/0067, adr/0062).
    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Analyse until `cancel` fires or the feed closes. `input` is borrowed
    /// so an analyzer made again after one died reads on where it stopped.
    pub async fn run(
        self,
        input: &mut mpsc::Receiver<AnalysisAccessUnit>,
        cancel: CancellationToken,
    ) {
        let mut state = State::new(&self);
        state.rate.report(Some(state.shedder.rate()));
        // An analyzer this one replaces may have died with its rate lowered.
        self.recover_rate("analyzer started at the configured rate");
        let mut review_tick = tokio::time::interval(REVIEW_TICK);
        review_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = review_tick.tick() => Step::Tick,
                result = async {
                    match state.inflight.as_mut() {
                        Some(inflight) => (&mut inflight.rx).await,
                        None => std::future::pending().await,
                    }
                } => Step::Inferred(result),
                unit = input.recv() => match unit {
                    Some(unit) => Step::Unit(unit),
                    None => break,
                },
            };
            match event {
                Step::Inferred(result) => {
                    if let Some(inflight) = state.inflight.take() {
                        self.on_inferred(&mut state, inflight, result).await;
                    }
                }
                Step::Unit(unit) => self.on_unit(&mut state, unit).await,
                Step::Tick => {
                    let closed = state.review.tick(self.outputs.clock.now());
                    state.stills.closed(&closed);
                    self.write_reviews(&mut state, closed).await;
                    self.write_activity(&mut state, self.outputs.clock.now())
                        .await;
                }
            }
            self.adjust_rate(&mut state);
        }
        state.rate.report(None);
        self.recover_rate("analyzer stopped");
        // Stopping ends the open review item where its last object was seen.
        let closed = state.review.close();
        self.write_reviews(&mut state, closed.clone()).await;
        state.inflight = None;
        self.write_activity(&mut state, Timestamp::MAX).await;
        self.scheduler.forget(self.camera_id);
        tokio::join!(
            state.stills.finish(&closed),
            state.faces.finish(),
            state.plates.finish()
        );
        debug!(camera_id = %self.camera_id, "camera analyzer stopped");
    }

    async fn on_unit(&self, state: &mut State, unit: AnalysisAccessUnit) {
        if unit.codec != KeyframeCodec::H264 {
            if !state.codec_excluded {
                state.codec_excluded = true;
                warn!(camera_id = %self.camera_id, codec = unit.codec.as_str(),
                    "camera's analysis stream is not H.264; it records but is not analysed. \
                     Configure an H.264 substream_url (adr/0013)");
                self.health.degrade_cause(
                    CAUSE_CODEC,
                    format!(
                        "analysis stream codec {} is not H.264 (adr/0013)",
                        unit.codec
                    ),
                );
                state.rate.report(None);
            }
            return;
        }
        if std::mem::take(&mut state.codec_excluded) {
            self.health
                .recover_cause(CAUSE_CODEC, "analysis stream is H.264 again");
            state.rate.report(Some(state.shedder.rate()));
        }
        let plan = self.config.motion.plan();
        if !state.resync.admit(plan, unit.keyframe) {
            state.luma_live = false;
            return;
        }
        let keep = state.sampler.admit(unit.pts);
        let Some(decoder) = state.decoder.take() else {
            return;
        };
        let (decoder, frame) = decode_blocking(
            self.camera_id,
            decoder,
            unit.payload,
            unit.pts,
            keep,
            || SubstreamDecoder::new().ok().map(Box::new),
        )
        .await;
        state.decoder = decoder;
        match frame {
            Ok(frame) => {
                self.note_decode_success(state);
                if let Some(meter) = &self.meter {
                    meter.decoded(self.lag_since(unit.received_at));
                }
                if let Some(frame) = frame {
                    self.on_frame(state, frame, unit.received_at, plan);
                }
            }
            Err(_) => self.note_decode_failure(state),
        }
    }
}

#[cfg(test)]
mod tests;
