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
//! item with the zones it counts in (adr/0038), which leaves out a stationary
//! one that was only re-checked (adr/0059), a newly confirmed track becomes
//! one detection event under that item, and a confirmed `person` track is
//! handed to the face stack, cropped, until it is matched or out of attempts.
//!
//! Every decoded frame has the camera's masks applied first, so masked
//! pixels reach neither motion, inference nor the face stack (adr/0038), nor
//! the still frames cut from what was decoded anyway (adr/0065).
//!
//! How much of each frame moved, and which objects were active in it, is
//! gathered into the camera's motion-activity series (adr/0070).
//!
//! A camera whose motion source is its own ONVIF detector (adr/0035)
//! decodes only while that detector reports motion, resuming at a
//! keyframe, and infers on whole-frame tiles instead of luma regions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{
    AnalysisRate, CameraId, CameraMeter, HealthRegistry, HealthSignal, MaskConfig, ReviewItemRow,
    ZoneConfig,
};
use jiff::Timestamp;
use metrics::{counter, gauge, histogram};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::activity::ActivitySeries;
use super::decode::{FrameSampler, SubstreamDecoder, decode_blocking};
use super::device_motion::{AnalysisMotion, Resync, UnitPlan};
use super::emit::{AnalysisOutputs, Emitter};
use super::faces::FaceStack;
use super::feed::AnalysisAccessUnit;
use super::frame::{PixelRect, YuvFrame};
use super::inference::{InferenceError, InferenceOutcome, InferenceScheduler, RegionCrop};
use super::mask::FrameMask;
use super::regions::{MotionRegionConfig, MotionRegionDetector, RegionTargets, full_frame_tiles};
use super::review::{ReviewFootage, ReviewGrouper, SeenObject};
use super::shedding::{RateShedder, SheddingConfig};
use super::stills::{Sighting, StillCapture};
use super::tracker::{Track, TrackEvent, Tracker, TrackerConfig};
use super::zones::ZoneEvaluator;
use crate::decoder::KeyframeCodec;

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
    /// Face matching on confirmed `person` tracks, when present.
    pub faces: Option<FaceStack>,
    /// Face attempts per person track before giving up on it.
    pub max_face_attempts: u32,
    /// Consecutive decode failures before `cv:camera:{id}` degrades; `0`
    /// never degrades.
    pub decode_failure_threshold: u32,
    /// What triggers inference (adr/0035).
    pub motion: AnalysisMotion,
    /// Regions of the frame analysis never sees (adr/0038).
    pub masks: Vec<MaskConfig>,
    /// The camera's zones, whose object filters decide which review items
    /// are alerts (adr/0038).
    pub zones: Vec<ZoneConfig>,
    /// Quiet time after which a review item closes (adr/0038).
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

/// The frame an inference request was made from.
struct Inflight {
    rx: oneshot::Receiver<Result<InferenceOutcome, InferenceError>>,
    frame: YuvFrame,
    /// Where the frame had motion.
    motion: Vec<PixelRect>,
    received_at: Timestamp,
}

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
    /// camera's meter (adr/0060, adr/0062).
    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// How long ago ingest received something, by the pipeline's clock.
    fn lag_since(&self, received_at: Timestamp) -> Duration {
        let lag = self.outputs.clock.now().duration_since(received_at);
        Duration::try_from(lag).unwrap_or(Duration::ZERO)
    }

    /// Analyse until `cancel` fires or the feed closes. `input` is borrowed
    /// so an analyzer made again after one died reads on where it stopped.
    pub async fn run(
        self,
        input: &mut mpsc::Receiver<AnalysisAccessUnit>,
        cancel: CancellationToken,
    ) {
        let mut state = State::new(&self);
        // An analyzer this one replaces may have died with its rate lowered.
        self.report_rate(Some(state.shedder.rate()));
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
        self.report_rate(None);
        self.recover_rate("analyzer stopped");
        // Stopping ends the open review item where its last object was seen.
        let closed = state.review.close();
        self.write_reviews(&mut state, closed.clone()).await;
        state.inflight = None;
        self.write_activity(&mut state, Timestamp::MAX).await;
        self.scheduler.forget(self.camera_id);
        state.stills.finish(&closed).await;
        debug!(camera_id = %self.camera_id, "camera analyzer stopped");
    }

    /// Lower or restore the analysis rate as this camera's lag asks
    /// (adr/0062).
    fn adjust_rate(&self, state: &mut State) {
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
        self.report_rate(Some(rate));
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

    /// `None` once the analyzer stopped, which the gauges read as 0.
    fn report_rate(&self, rate: Option<AnalysisRate>) {
        if let Some(meter) = &self.meter {
            meter.analysis_rate(rate);
        }
        let (fps, steps) = rate.map_or((0.0, 0), |r| (r.fps, r.shed_steps));
        let camera = self.camera_id.to_string();
        gauge!("falcon_vision_analysis_fps", "camera" => camera.clone()).set(f64::from(fps));
        gauge!("falcon_vision_analysis_shed_steps", "camera" => camera).set(f64::from(steps));
    }

    fn recover_rate(&self, detail: &str) {
        self.health.recover_cause(CAUSE_ANALYSIS_RATE, detail);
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
            }
            return;
        }
        if std::mem::take(&mut state.codec_excluded) {
            self.health
                .recover_cause(CAUSE_CODEC, "analysis stream is H.264 again");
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

    fn on_frame(&self, state: &mut State, frame: YuvFrame, received_at: Timestamp, plan: UnitPlan) {
        counter!("falcon_vision_frames_analysed_total").increment(1);
        // Masked pixels are gone before motion, inference and face crops
        // read the frame (adr/0038).
        let frame = state.masks.apply(frame);
        state.stills.frame(&frame, received_at);
        // A background left stale while luma was not running would report
        // the whole gap as motion, so it is re-learnt.
        if plan.luma && !state.luma_live {
            state.regions.reset();
        }
        state.luma_live = plan.luma;
        let (width, height) = (frame.width(), frame.height());
        let mut motion = if plan.luma {
            let masked = state.masks.union_for(width, height);
            let resets = state.regions.lightswitch_resets();
            let motion = state.regions.detect_masked(&frame, masked.as_deref());
            if state.regions.lightswitch_resets() > resets {
                debug!(camera_id = %self.camera_id,
                    "lighting change; the motion background starts over");
                counter!("falcon_vision_motion_lightswitch_resets_total",
                    "camera" => self.camera_id.to_string())
                .increment(1);
            }
            motion
        } else {
            Vec::new()
        };
        // A device's motion counts as the whole frame's: it does not say
        // where it was.
        let motion_area = match (motion.is_empty(), plan.tiles) {
            (true, true) => 1.0,
            (true, false) => 0.0,
            (false, _) => state.regions.motion_area(),
        };
        state.activity.frame(received_at, motion_area);
        let regions = if motion.is_empty() && plan.tiles {
            motion = vec![PixelRect::new(0, 0, width, height)];
            full_frame_tiles(
                width,
                height,
                self.scheduler.input_size(),
                self.config.regions.max_regions,
            )
        } else {
            let looks = state.tracker.looks(&motion);
            let targets = RegionTargets {
                tracks: &looks.now,
                motion: &motion,
                rechecks: &looks.rechecks,
            };
            state.regions.regions(&targets, width, height)
        };
        if regions.is_empty() {
            return;
        }
        if state.inflight.is_some() {
            counter!("falcon_vision_frames_shed_total").increment(1);
            return;
        }
        let crops: Vec<RegionCrop> = regions
            .into_iter()
            .map(|rect| RegionCrop::cut(&frame, rect))
            .collect();
        let rx = self.scheduler.submit(self.camera_id, crops);
        state.inflight = Some(Inflight {
            rx,
            frame,
            motion,
            received_at,
        });
    }

    async fn on_inferred(
        &self,
        state: &mut State,
        inflight: Inflight,
        result: Result<Result<InferenceOutcome, InferenceError>, oneshot::error::RecvError>,
    ) {
        // A request that failed late was as slow as one that answered late.
        let lag = self.lag_since(inflight.received_at);
        state.shedder.observe(lag);
        let outcome = match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => {
                debug!(camera_id = %self.camera_id, error = %e, "inference request ended");
                return;
            }
            Err(_) => return,
        };
        if let Some(meter) = &self.meter {
            meter.inferred(outcome.latency);
        }
        histogram!("falcon_vision_analysis_lag_seconds").record(lag.as_secs_f64());
        let pts = inflight.frame.pts();
        let events = state
            .tracker
            .update(pts, &outcome.covered, &outcome.detections);
        // Every confirmed object matched in this frame has its zones
        // evaluated, active or not: a still one keeps loitering (adr/0038).
        // This runs before newly confirmed tracks are reported, so their
        // detections name the item they join.
        let (width, height) = (inflight.frame.width(), inflight.frame.height());
        let seen: Vec<SeenObject> = state
            .tracker
            .sightings(pts, &inflight.motion)
            .map(|(t, active)| SeenObject {
                track_id: t.id,
                label: t.label.clone(),
                score: t.confidence,
                zones: state.zones.evaluate(t, width, height, pts),
                active,
            })
            .collect();
        for object in seen.iter().filter(|o| o.active) {
            state.activity.object(inflight.received_at, &object.label);
        }
        let (recording_id, segment_id) = state.emitter.footage(&self.outputs);
        let changed = state.review.observe(
            self.outputs.clock.now(),
            &seen,
            ReviewFootage {
                recording_id,
                segment_id,
            },
        );
        let review_item_id = state.review.current();
        state.stills.observe(
            &changed,
            review_item_id,
            (&inflight.frame, inflight.received_at),
            state
                .tracker
                .sightings(pts, &inflight.motion)
                .map(|(track, active)| Sighting {
                    track,
                    active,
                    score: state.tracker.last_score(track),
                }),
        );
        self.write_reviews(state, changed).await;
        for event in events {
            match event {
                TrackEvent::Confirmed(track) => {
                    if let Err(e) = state
                        .emitter
                        .track_confirmed(&self.outputs, &track, review_item_id)
                        .await
                    {
                        warn!(camera_id = %self.camera_id, error = %e, "detection not recorded");
                    }
                }
                TrackEvent::Lost(track) => {
                    state.face_attempts.remove(&track.id);
                    state.zones.forget(track.id);
                    state.review.forget(track.id);
                }
            }
        }
        if let Some(faces) = &self.config.faces {
            let people: Vec<Track> = state
                .tracker
                .tracks()
                .iter()
                .filter(|t| t.confirmed && t.label == "person" && t.last_seen == pts)
                .filter(|t| {
                    state
                        .face_attempts
                        .get(&t.id)
                        .is_none_or(|a| *a < self.config.max_face_attempts)
                })
                .cloned()
                .collect();
            for person in people {
                let found = faces.match_person(&inflight.frame, &person.bbox).await;
                let matched = found.is_some();
                if let Some((m, face_box)) = found
                    && let Err(e) = state
                        .emitter
                        .face_matched(&self.outputs, &m, face_box, review_item_id)
                        .await
                {
                    warn!(camera_id = %self.camera_id, error = %e, "face match not recorded");
                }
                let attempts = state.face_attempts.entry(person.id).or_insert(0);
                // A matched person needs no further attempts.
                *attempts = if matched {
                    self.config.max_face_attempts
                } else {
                    *attempts + 1
                };
            }
        }
    }

    /// Write `rows` after any still pending from a failed write, in order.
    /// A row that fails waits for the next tick; a later row for the same
    /// item replaces it, since each row carries the item's whole state.
    async fn write_reviews(&self, state: &mut State, rows: Vec<ReviewItemRow>) {
        for row in rows {
            state.review_pending.retain(|p| p.id != row.id);
            state.review_pending.push(row);
        }
        while let Some(row) = state.review_pending.first() {
            if let Err(e) = self.outputs.reviews.upsert_review_item(row).await {
                warn!(camera_id = %self.camera_id, review_item_id = %row.id, error = %e,
                    "review item not recorded; retrying");
                counter!("falcon_vision_review_write_failures_total").increment(1);
                state.review_sweep = true;
                break;
            }
            if row.ended_at.is_some() {
                counter!("falcon_vision_review_items_total",
                    "severity" => row.severity.as_str())
                .increment(1);
            }
            state.review_pending.remove(0);
        }
        if state.review_pending.len() > MAX_PENDING_REVIEWS {
            let excess = state.review_pending.len() - MAX_PENDING_REVIEWS;
            warn!(camera_id = %self.camera_id, dropped = excess,
                "review item writes kept failing; dropping the oldest");
            state.review_pending.drain(..excess);
        }
        // Once nothing is pending, close what an earlier analyzer of this
        // camera, or a write this one lost, left open: at start, and after
        // any failed write, since a dropped closing row cannot be retried.
        if state.review_sweep && state.review_pending.is_empty() {
            match self
                .outputs
                .reviews
                .close_open_review_items(Some(self.camera_id), state.review.current())
                .await
            {
                Ok(closed) => {
                    state.review_sweep = false;
                    if closed > 0 {
                        warn!(camera_id = %self.camera_id, closed,
                            "closed review items left open by a lost write");
                        counter!("falcon_vision_review_items_reclosed_total").increment(closed);
                    }
                }
                Err(e) => {
                    warn!(camera_id = %self.camera_id, error = %e,
                        "leftover review items not closed; retrying");
                    counter!("falcon_vision_review_write_failures_total").increment(1);
                }
            }
        }
    }

    /// Write the activity buckets that ended by `now`, oldest first (adr/0070).
    /// One a request still out may add labels to waits for it, and one whose
    /// write fails waits for the next tick.
    async fn write_activity(&self, state: &mut State, now: Timestamp) {
        let before = state
            .inflight
            .as_ref()
            .map_or(now, |inflight| now.min(inflight.received_at));
        while let Some(row) = state.activity.finished(before) {
            if let Err(e) = self.outputs.sink.record_activity(&row).await {
                warn!(camera_id = %self.camera_id, bucket = %row.started_at, error = %e,
                    "activity bucket not recorded; retrying");
                counter!("falcon_vision_activity_write_failures_total").increment(1);
                break;
            }
            state.activity.written(&row);
        }
        let dropped = state.activity.trim();
        if dropped > 0 {
            warn!(camera_id = %self.camera_id, dropped,
                "activity writes kept failing; dropping the oldest buckets");
            counter!("falcon_vision_activity_dropped_total").increment(dropped as u64);
        }
    }

    fn note_decode_failure(&self, state: &mut State) {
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

    fn note_decode_success(&self, state: &mut State) {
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

enum Step {
    Inferred(Result<Result<InferenceOutcome, InferenceError>, oneshot::error::RecvError>),
    Unit(AnalysisAccessUnit),
    Tick,
}

/// The analyzer's mutable state, owned by its task.
struct State {
    decoder: Option<Box<SubstreamDecoder>>,
    sampler: FrameSampler,
    shedder: RateShedder,
    regions: MotionRegionDetector,
    masks: FrameMask,
    tracker: Tracker,
    zones: ZoneEvaluator,
    review: ReviewGrouper,
    review_pending: Vec<ReviewItemRow>,
    /// Whether this camera's leftover open review items are to be closed
    /// once nothing is pending.
    review_sweep: bool,
    emitter: Emitter,
    stills: StillCapture,
    activity: ActivitySeries,
    inflight: Option<Inflight>,
    face_attempts: HashMap<u64, u32>,
    decode_failures: u32,
    codec_excluded: bool,
    resync: Resync,
    /// Whether the last analysed frame ran luma motion.
    luma_live: bool,
}

impl State {
    fn new(analyzer: &CameraAnalyzer) -> Self {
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
            face_attempts: HashMap::new(),
            decode_failures: 0,
            codec_excluded: false,
            resync: Resync::default(),
            luma_live: true,
        }
    }
}

#[cfg(test)]
mod tests;
