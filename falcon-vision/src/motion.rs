//! Motion gating.
//!
//! A camera in motion mode marks each chunk by whether anything is
//! "happening" in the scene, and retention keeps or discards the chunk on
//! that mark (adr/0044); the recorder writes every frame either way.
//! [`LumaDeltaGate`] is the production gate
//! ([stream/recording](../../docs/stream/recording.md) Design).

mod compare;
mod config;
mod fail_open;
mod luma;
pub(crate) mod onvif;
mod payload;
#[cfg(test)]
mod tests;
mod windows;

use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{ZoneMask, rasterize_polygon};
use image::DynamicImage;
use metrics::counter;
use parking_lot::Mutex;
use tracing::debug;

use falcon_media::{FrameKind, MediaFrame};
use falcon_media::{MotionDecision, MotionGate, StreamError};
use luma::LumaFrame;
use windows::ArrivalWindows;

use compare::rebuild_masks_if_stale;
pub use config::{AnalysisCapability, LumaDeltaConfig, MotionZone};
pub use payload::PayloadDeltaGate;

/// Fixed analysis-buffer width ([stream/recording] `LumaDeltaGate` step 1):
/// resolution-independent, so a 4K and a 720p camera share one threshold
/// scale. Shared with `falcon-core`, where config validation rasterizes zone
/// polygons at the same resolution
/// ([configuration](../../docs/configuration.md) zone rasterization rule).
pub const ANALYSIS_WIDTH: u32 = falcon_core::ZONE_ANALYSIS_WIDTH;
/// Fixed analysis-buffer height (16:9 companion of [`ANALYSIS_WIDTH`]).
pub const ANALYSIS_HEIGHT: u32 = falcon_core::ZONE_ANALYSIS_HEIGHT;

/// While `Idle`, a candidate confirms only below this mean SSIM
/// ([stream/recording] `LumaDeltaGate` step 5).
const SSIM_CONFIRM_IDLE: f64 = 0.90;
/// While `Active`, the confirm bound relaxes to this — half of the
/// hard-to-arm / easy-to-stay-armed hysteresis.
const SSIM_CONFIRM_ACTIVE: f64 = 0.95;
/// While `Active`, each zone's sensitivity is multiplied by this — the other
/// half of the hysteresis.
const ACTIVE_SENSITIVITY_FACTOR: f32 = 0.5;

/// Video keyframes decided before their own analysis arrived — with **no**
/// analysis verdict having *ever* arrived on this gate — after which the
/// gate latches permanently open ([stream/recording] D11 fail-open latch).
/// A gated camera
/// whose analysis feed never delivers a single verdict (a codec the selected
/// decode backend cannot decode, a crash-looping decoder, CV
/// misconfiguration) would otherwise hold its initial `Idle` verdict forever
/// and record **nothing** — the silent zero-footage failure a surveillance
/// recorder must never exhibit. Ten keyframes is seconds of stream at
/// realistic GOPs: long enough that a slow-starting CV feed doesn't trip it,
/// short enough that the footage lost before the latch is negligible.
pub const STARVATION_FAIL_OPEN_KEYFRAMES: u32 = 10;

#[derive(Debug)]
struct GateState {
    /// The retained analysis baseline; `None` at startup and after a
    /// timeline reset, when the next keyframe seeds it fresh.
    baseline: Option<LumaFrame>,
    /// `true` = `Active` (record), `false` = `Idle` (skip).
    active: bool,
    /// PTS of the last *confirmed* trigger; the cooldown counts from here.
    last_confirmed_pts: Option<Duration>,
    /// PTS of the last analyzed keyframe; regressions signal a fresh
    /// timeline (reconnect), which resets the baseline.
    last_analyzed_pts: Option<Duration>,
    /// Per-zone bitmasks, parallel to `LumaDeltaConfig::zones` — rasterized
    /// once at gate construction (the standard analysis resolution) and
    /// rebuilt only if the analysis dimensions turn out to differ (a source
    /// smaller than the analysis buffer, or a resolution rollover). Empty
    /// when no zones are configured. Never rebuilt per frame.
    masks: Vec<ZoneMask>,
    /// Audio force-open windows ([stream/recording] "Audio-triggered
    /// force-open"; cv/audio.md "Audio-triggered recording"): `decide`
    /// returns `Record` unconditionally for a frame whose `received_at`
    /// falls inside one. Arrival time, not media time — the sound event that
    /// arms it carries no PTS on this camera's media timeline — and not the
    /// instant of the decision, which trails arrival by the recorder's lag
    /// (#110).
    forced_open: ArrivalWindows,
    /// Fail-open latch ([stream/recording] D11): `true` once the gate has
    /// concluded its analysis feed can never (or does never) deliver a
    /// verdict — the camera's codec is un-analyzable on the selected decode
    /// backend, or [`STARVATION_FAIL_OPEN_KEYFRAMES`] keyframe rendezvous
    /// timed out with no verdict ever arriving. While set, `decide` returns
    /// `Record` unconditionally. One-way for the gate's lifetime: a chain
    /// rebuild or reconnect-supervisor restart builds a fresh gate.
    fail_open: bool,
    /// Video keyframes decided before their analysis while no analysis
    /// verdict has ever arrived; drives the starvation half of the
    /// fail-open latch. Irrelevant once any verdict lands.
    starvation_timeouts: u32,
    /// PTS of the last video frame `decide` answered (adr/0053).
    decided_pts: Option<Duration>,
    /// PTS of the first frame of the current run of `Skip` answers, `None`
    /// while the gate answers `Record`: the footage a late trigger marks
    /// starts no earlier than this.
    skipped_from: Option<Duration>,
    /// The earliest PTS analysis confirmed motion at after `decide` had
    /// answered `Skip` for it, not yet taken by the recorder.
    late_motion: Option<Duration>,
}

/// The production motion gate ([stream/recording] Design): downscaled
/// decoded-keyframe luma delta with SSIM refinement and cooldown hysteresis.
///
/// The gate never decodes (recording.md D8). The CV keyframe path decodes
/// every keyframe once and hands the image to [`Self::observe_keyframe`]
/// unconditionally — upstream of the CV sampling throttle
/// ([stream/keyframes] "Two consumers") — while the recorder consults
/// [`MotionGate::decide`] per frame. `decide` never waits for analysis
/// (adr/0053): it answers with the verdict the gate holds. A trigger that
/// analysis confirms at a keyframe `decide` has already answered `Skip` for
/// is reported through [`MotionGate::take_late_motion`], so the recorder
/// marks the footage from the triggering keyframe on, however late the
/// analysis was.
pub struct LumaDeltaGate {
    camera: String,
    config: LumaDeltaConfig,
    state: Mutex<GateState>,
    /// The selected CV decode backend's codec capability, when the
    /// composition root supplied it ([`Self::with_analysis_capability`]).
    /// `None` (tests, benches) skips the codec check; the starvation latch
    /// still guards every other feed failure.
    analysis_capability: Option<AnalysisCapability>,
}

impl std::fmt::Debug for LumaDeltaGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LumaDeltaGate")
            .field("camera", &self.camera)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl LumaDeltaGate {
    #[must_use]
    pub fn new(camera_id: falcon_core::CameraId, config: LumaDeltaConfig) -> Self {
        // Rasterize the zone masks once, up front ([stream/recording]
        // "Rasterized once at config load, never per frame"). Config
        // validation already rejected any polygon whose mask is empty at
        // this resolution.
        let masks = config
            .zones
            .iter()
            .map(|z| rasterize_polygon(&z.polygon, ANALYSIS_WIDTH, ANALYSIS_HEIGHT))
            .collect();
        Self {
            camera: camera_id.to_string(),
            config,
            state: Mutex::new(GateState {
                baseline: None,
                active: false,
                last_confirmed_pts: None,
                last_analyzed_pts: None,
                masks,
                forced_open: ArrivalWindows::default(),
                fail_open: false,
                starvation_timeouts: 0,
                decided_pts: None,
                skipped_from: None,
                late_motion: None,
            }),
            analysis_capability: None,
        }
    }

    /// Install the selected CV decode backend's codec capability
    /// ([stream/recording] D11): a frame whose codec the backend cannot
    /// decode at all latches the gate open immediately — the analysis feed
    /// can never deliver a verdict for it, so waiting out the starvation
    /// latch would only lose the first keyframes' footage.
    #[must_use]
    pub fn with_analysis_capability(mut self, capability: AnalysisCapability) -> Self {
        self.analysis_capability = Some(capability);
        self
    }

    /// Analyze one decoded keyframe ([stream/recording] `LumaDeltaGate`
    /// pipeline). Called by the CV keyframe path for **every** decoded
    /// keyframe, unconditionally — never by the recorder, and never behind
    /// the CV sampling throttle.
    pub fn observe_keyframe(&self, pts: Duration, image: &DynamicImage) {
        let current = LumaFrame::from_image(image, ANALYSIS_WIDTH, ANALYSIS_HEIGHT);
        let mut guard = self.state.lock();
        // Reborrow so `baseline` (shared) and `masks` (exclusive) can be
        // borrowed independently below.
        let state = &mut *guard;

        // A PTS regression means a fresh media timeline (reconnect /
        // rollover): diffing across it would compare unrelated time bases,
        // and a stale `last_confirmed_pts` larger than every new PTS would
        // wedge the cooldown open forever. Re-seed the baseline and restart
        // the cooldown window on the new timeline.
        if state.last_analyzed_pts.is_some_and(|last| pts < last) {
            state.baseline = None;
            if state.active {
                state.last_confirmed_pts = Some(pts);
            }
            state.late_motion = None;
        }

        let mut confirmed = false;
        if let Some(baseline) = state
            .baseline
            .as_ref()
            .filter(|b| b.same_dimensions(&current))
        {
            confirmed = if self.config.zones.is_empty() {
                // No zones configured: one implicit zone covering the whole
                // frame at the camera's `motion_sensitivity`, reported as
                // `zone="frame"` — the pre-zone (S64) behavior, unchanged.
                self.analyze_whole_frame(baseline, &current, state.active)
            } else {
                rebuild_masks_if_stale(&self.config.zones, &mut state.masks, current.dimensions());
                self.analyze_zones(baseline, &current, &state.masks, state.active)
            };
        }

        if confirmed {
            // Late motion (adr/0053): `decide` already answered `Skip` for
            // this keyframe, so the recorder marks the footage from here,
            // or from where the `Skip` answers began if that is later.
            if let (Some(skipped_from), Some(decided)) = (state.skipped_from, state.decided_pts)
                && pts <= decided
            {
                let from = pts.max(skipped_from);
                state.late_motion = Some(state.late_motion.map_or(from, |l| l.min(from)));
            }
            state.last_confirmed_pts = Some(pts);
            if !state.active {
                state.active = true;
                counter!("falcon_motion_state_transitions_total",
                    "camera" => self.camera.clone(), "to" => "active")
                .increment(1);
                debug!(camera = %self.camera, pts_ms = pts.as_millis(), "motion gate armed");
            }
        } else if state.active {
            // Release only after `cooldown` of media time with no confirmed
            // trigger; every confirmed trigger above restarts the window.
            let since_confirmed = state
                .last_confirmed_pts
                .map_or(Duration::MAX, |last| pts.saturating_sub(last));
            if since_confirmed >= self.config.cooldown {
                state.active = false;
                counter!("falcon_motion_state_transitions_total",
                    "camera" => self.camera.clone(), "to" => "idle")
                .increment(1);
                debug!(camera = %self.camera, pts_ms = pts.as_millis(), "motion gate released");
            }
        }

        // Retain unconditionally (confirmed or not) so slow scene evolution
        // is absorbed rather than accumulating into a spurious trigger.
        state.baseline = Some(current);
        state.last_analyzed_pts = Some(pts);
    }

    fn verdict(&self) -> MotionDecision {
        let state = self.state.lock();
        if state.fail_open || state.active {
            MotionDecision::Record
        } else {
            MotionDecision::Skip
        }
    }

    /// Whether the analysis side has already covered `pts`.
    fn analyzed_up_to(&self, pts: Duration) -> bool {
        self.state
            .lock()
            .last_analyzed_pts
            .is_some_and(|p| p >= pts)
    }

    /// Remember the answer `decide` gave for the video frame at `pts`, so
    /// a trigger analysis confirms for it later is reported as late motion.
    /// A PTS regression starts a fresh media timeline and forgets the old
    /// one's answers.
    fn note_decided(&self, pts: Duration, verdict: MotionDecision) {
        let mut state = self.state.lock();
        if state.decided_pts.is_some_and(|last| pts < last) {
            state.skipped_from = None;
            state.late_motion = None;
        }
        state.decided_pts = Some(pts);
        match verdict {
            MotionDecision::Skip => {
                state.skipped_from.get_or_insert(pts);
            }
            MotionDecision::Record => state.skipped_from = None,
        }
    }
}

#[async_trait]
impl MotionGate for LumaDeltaGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let verdict = self.verdict_for(frame);
        if matches!(frame.kind, FrameKind::Video(_)) {
            self.note_decided(frame.pts, verdict);
        }
        Ok(verdict)
    }

    fn take_late_motion(&self) -> Option<Duration> {
        self.state.lock().late_motion.take()
    }

    fn name(&self) -> &'static str {
        "luma_delta"
    }
}
