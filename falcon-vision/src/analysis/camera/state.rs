//! What an analyzer carries from one frame to the next.

use falcon_core::ReviewItemRow;
use jiff::Timestamp;
use tokio::sync::oneshot;
use tracing::warn;

use super::CameraAnalyzer;
use super::rate::RateReport;
use crate::analysis::activity::ActivitySeries;
use crate::analysis::decode::{FrameSampler, SubstreamDecoder};
use crate::analysis::device_motion::Resync;
use crate::analysis::emit::Emitter;
use crate::analysis::faces::FaceWatch;
use crate::analysis::feed::AnalysisAccessUnit;
use crate::analysis::frame::{PixelRect, YuvFrame};
use crate::analysis::inference::{InferenceError, InferenceOutcome};
use crate::analysis::mask::FrameMask;
use crate::analysis::plates::PlateWatch;
use crate::analysis::regions::MotionRegionDetector;
use crate::analysis::review::ReviewGrouper;
use crate::analysis::shedding::RateShedder;
use crate::analysis::stills::StillCapture;
use crate::analysis::tracker::Tracker;
use crate::analysis::zones::ZoneEvaluator;

/// The frame an inference request was made from.
pub(super) struct Inflight {
    pub(super) rx: oneshot::Receiver<Result<InferenceOutcome, InferenceError>>,
    pub(super) frame: YuvFrame,
    /// Where the frame had motion.
    pub(super) motion: Vec<PixelRect>,
    pub(super) received_at: Timestamp,
}

pub(super) enum Step {
    Inferred(Result<Result<InferenceOutcome, InferenceError>, oneshot::error::RecvError>),
    Unit(AnalysisAccessUnit),
    Tick,
}

/// The analyzer's mutable state, owned by its task.
pub(super) struct State {
    pub(super) decoder: Option<Box<SubstreamDecoder>>,
    pub(super) sampler: FrameSampler,
    pub(super) shedder: RateShedder,
    pub(super) rate: RateReport,
    pub(super) regions: MotionRegionDetector,
    pub(super) masks: FrameMask,
    pub(super) tracker: Tracker,
    pub(super) zones: ZoneEvaluator,
    pub(super) review: ReviewGrouper,
    pub(super) review_pending: Vec<ReviewItemRow>,
    /// Whether this camera's leftover open review items are to be closed
    /// once nothing is pending.
    pub(super) review_sweep: bool,
    pub(super) emitter: Emitter,
    pub(super) stills: StillCapture,
    pub(super) activity: ActivitySeries,
    pub(super) inflight: Option<Inflight>,
    pub(super) faces: FaceWatch,
    pub(super) plates: PlateWatch,
    pub(super) decode_failures: u32,
    pub(super) codec_excluded: bool,
    pub(super) resync: Resync,
    /// Whether the last analysed frame ran luma motion.
    pub(super) luma_live: bool,
}

impl State {
    pub(super) fn new(analyzer: &CameraAnalyzer) -> Self {
        let mut regions = analyzer.config.regions.clone();
        regions.min_side = analyzer.scheduler.input_size();
        Self {
            decoder: match SubstreamDecoder::new() {
                Ok(d) => Some(Box::new(d)),
                Err(e) => {
                    warn!(camera_id = %analyzer.camera_id, error = %e, "substream decoder unavailable");
                    None
                }
            },
            sampler: FrameSampler::new(analyzer.config.analysis_fps),
            shedder: RateShedder::new(
                analyzer.config.analysis_fps,
                analyzer.config.shedding.clone(),
            ),
            rate: RateReport::claim(analyzer.camera_id, analyzer.meter.clone()),
            regions: MotionRegionDetector::new(regions),
            masks: FrameMask::new(&analyzer.config.masks),
            tracker: Tracker::new(analyzer.config.tracker.clone()),
            zones: ZoneEvaluator::new(&analyzer.config.zones),
            review: ReviewGrouper::new(
                analyzer.camera_id,
                analyzer.config.review_gap,
                !analyzer.config.zones.is_empty(),
            ),
            review_pending: Vec::new(),
            review_sweep: true,
            emitter: Emitter::new(analyzer.camera_id, analyzer.config.event_debounce),
            stills: StillCapture::start(analyzer.camera_id, analyzer.outputs.stills.clone()),
            activity: ActivitySeries::new(analyzer.camera_id),
            inflight: None,
            faces: FaceWatch::start(
                analyzer.camera_id,
                analyzer.config.faces.clone(),
                &analyzer.outputs,
            ),
            plates: PlateWatch::new(
                analyzer.camera_id,
                analyzer.config.plates.clone(),
                &analyzer.outputs,
            ),
            decode_failures: 0,
            codec_excluded: false,
            resync: Resync::default(),
            luma_live: true,
        }
    }
}
