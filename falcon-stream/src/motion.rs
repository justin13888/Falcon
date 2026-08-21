//! Motion gating.
//!
//! The recorder optionally gates writes on whether anything is "happening"
//! in the scene. The default is to always record; configuring `motion_gating`
//! on a camera turns this on and selects [`LumaDeltaGate`], the production
//! gate ([stream/recording](../../docs/stream/recording.md) Design).

mod luma;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use image::DynamicImage;
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::debug;

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame};
use luma::LumaFrame;

/// Verdict from a motion detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionDecision {
    /// Record this frame.
    Record,
    /// Skip this frame.
    Skip,
}

/// Per-camera motion decision maker.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait MotionGate: Send + Sync + 'static {
    /// Inspect `frame`; return whether the recorder should keep it.
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError>;
    fn name(&self) -> &'static str;
}

/// Always returns `Record`. The neutral element for compositions.
#[derive(Debug, Clone, Default)]
pub struct AlwaysRecord;

#[async_trait]
impl MotionGate for AlwaysRecord {
    async fn decide(&self, _frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        Ok(MotionDecision::Record)
    }
    fn name(&self) -> &'static str {
        "always_record"
    }
}

/// Naive size-delta gate: emits `Record` if the payload size for the
/// current frame differs from the previous frame's by more than
/// `delta_bytes`.
///
/// **Retired to a dev/test stand-in** ([stream/recording] Design): it
/// approximates "something changed" only because keyframes and inter-frames
/// differ in size — a property of the encoder, not of the scene. It survives
/// for tests and benchmarks that need a deterministic, decode-free gate and
/// is never wired into production; [`LumaDeltaGate`] is the production gate.
#[derive(Debug)]
pub struct PayloadDeltaGate {
    delta_bytes: u32,
    last_size: AtomicU32,
}

impl PayloadDeltaGate {
    #[must_use]
    pub fn new(delta_bytes: u32) -> Self {
        Self {
            delta_bytes,
            last_size: AtomicU32::new(0),
        }
    }
}

#[async_trait]
impl MotionGate for PayloadDeltaGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let size = u32::try_from(frame.payload.len()).unwrap_or(u32::MAX);
        let prev = self.last_size.swap(size, Ordering::Relaxed);
        if size.abs_diff(prev) >= self.delta_bytes {
            Ok(MotionDecision::Record)
        } else {
            Ok(MotionDecision::Skip)
        }
    }
    fn name(&self) -> &'static str {
        "payload_delta"
    }
}

/// Fixed analysis-buffer width ([stream/recording] `LumaDeltaGate` step 1):
/// resolution-independent, so a 4K and a 720p camera share one threshold
/// scale.
pub const ANALYSIS_WIDTH: u32 = 320;
/// Fixed analysis-buffer height (16:9 companion of [`ANALYSIS_WIDTH`]).
pub const ANALYSIS_HEIGHT: u32 = 180;

/// While `Idle`, a candidate confirms only below this mean SSIM
/// ([stream/recording] `LumaDeltaGate` step 5).
const SSIM_CONFIRM_IDLE: f64 = 0.90;
/// While `Active`, the confirm bound relaxes to this — half of the
/// hard-to-arm / easy-to-stay-armed hysteresis.
const SSIM_CONFIRM_ACTIVE: f64 = 0.95;
/// While `Active`, each zone's sensitivity is multiplied by this — the other
/// half of the hysteresis.
const ACTIVE_SENSITIVITY_FACTOR: f32 = 0.5;

/// Bounded wait in [`LumaDeltaGate::decide`] for the analysis of the exact
/// keyframe being decided ([stream/recording] `LumaDeltaGate` rendezvous).
/// The trigger transition is retroactive to the triggering keyframe — an IDR
/// skipped before its verdict lands poisons the whole GOP — so `decide`
/// waits for that keyframe's analysis; the bound keeps the recording path
/// from being hostage to a stalled or lagging CV feed (keyframes.md D1). On
/// timeout the gate holds its last verdict.
pub const VERDICT_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Per-camera thresholds for [`LumaDeltaGate`], populated from the
/// `cameras.<label>.motion_*` config keys ([configuration](../../docs/configuration.md)).
#[derive(Debug, Clone)]
pub struct LumaDeltaConfig {
    /// Fraction of the (zone's) analysis pixels that must change before the
    /// zone fires (`motion_sensitivity`).
    pub sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed
    /// (`motion_luma_threshold`); below it is sensor noise.
    pub luma_threshold: u8,
    /// Media time (PTS delta, never wall clock — recording.md D2) that must
    /// pass with no confirmed trigger before `Active` releases to `Idle`
    /// (`motion_cooldown_seconds`).
    pub cooldown: Duration,
}

impl Default for LumaDeltaConfig {
    fn default() -> Self {
        Self {
            sensitivity: 0.02,
            luma_threshold: 12,
            cooldown: Duration::from_secs(10),
        }
    }
}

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
}

/// The production motion gate ([stream/recording] Design): downscaled
/// decoded-keyframe luma delta with SSIM refinement and cooldown hysteresis.
///
/// The gate never decodes (recording.md D8). The CV keyframe path decodes
/// every keyframe once and hands the image to [`Self::observe_keyframe`]
/// unconditionally — upstream of the CV sampling throttle
/// ([stream/keyframes] "Two consumers") — while the recorder consults
/// [`MotionGate::decide`] per frame. `decide` on a video keyframe waits (a
/// bounded [`VERDICT_WAIT_TIMEOUT`]) for that keyframe's own analysis, so a
/// confirmed trigger is retroactive to the triggering keyframe and the
/// segment containing it is recorded whole; between keyframes the gate holds
/// its last verdict, so verdict changes always land on segment boundaries.
pub struct LumaDeltaGate {
    camera: String,
    config: LumaDeltaConfig,
    state: Mutex<GateState>,
    /// Rendezvous channel: `observe_keyframe` publishes the analyzed PTS,
    /// `decide` awaits coverage of the frame it is deciding.
    analyzed_tx: watch::Sender<Option<Duration>>,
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
        let (analyzed_tx, _rx) = watch::channel(None);
        Self {
            camera: camera_id.to_string(),
            config,
            state: Mutex::new(GateState {
                baseline: None,
                active: false,
                last_confirmed_pts: None,
                last_analyzed_pts: None,
            }),
            analyzed_tx,
        }
    }

    /// Analyze one decoded keyframe ([stream/recording] `LumaDeltaGate`
    /// pipeline). Called by the CV keyframe path for **every** decoded
    /// keyframe, unconditionally — never by the recorder, and never behind
    /// the CV sampling throttle.
    pub fn observe_keyframe(&self, pts: Duration, image: &DynamicImage) {
        let current = LumaFrame::from_image(image, ANALYSIS_WIDTH, ANALYSIS_HEIGHT);
        let mut state = self.state.lock();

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
        }

        let mut confirmed = false;
        if let Some(baseline) = state
            .baseline
            .as_ref()
            .filter(|b| b.same_dimensions(&current))
        {
            let delta = luma::pixel_delta(baseline, &current, self.config.luma_threshold);
            let fraction = delta.changed_fraction();
            // S64: one implicit zone covering the whole frame; per-polygon
            // zones (and their labels) arrive with S65.
            gauge!("falcon_motion_changed_fraction",
                "camera" => self.camera.clone(), "zone" => "frame")
            .set(f64::from(fraction));
            let sensitivity = if state.active {
                self.config.sensitivity * ACTIVE_SENSITIVITY_FACTOR
            } else {
                self.config.sensitivity
            };
            if fraction >= sensitivity {
                // SSIM refinement over the 8x8 windows that contain changed
                // pixels: a uniform illumination step changes *every* window
                // while preserving local structure (SSIM near 1.0, rejected);
                // a subject destroys structure exactly in the windows it
                // touches (SSIM far below, confirmed). Restricting the mean
                // to changed windows keeps a person at 2% of the frame from
                // being diluted to SSIM ~1.0 by the untouched 98%.
                let confirm_below = if state.active {
                    SSIM_CONFIRM_ACTIVE
                } else {
                    SSIM_CONFIRM_IDLE
                };
                let ssim =
                    luma::mean_ssim_changed_windows(baseline, &current, self.config.luma_threshold);
                confirmed = ssim.is_some_and(|s| s < confirm_below);
            }
        }

        if confirmed {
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
        drop(state);
        // Publish after the state update so a decide() woken by this send
        // observes the verdict this keyframe produced.
        self.analyzed_tx.send_replace(Some(pts));
    }

    fn verdict(&self) -> MotionDecision {
        if self.state.lock().active {
            MotionDecision::Record
        } else {
            MotionDecision::Skip
        }
    }

    /// Whether the analysis side has already covered `pts`.
    fn analyzed_up_to(&self, pts: Duration) -> bool {
        self.analyzed_tx.borrow().is_some_and(|p| p >= pts)
    }
}

#[async_trait]
impl MotionGate for LumaDeltaGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let video_keyframe = frame.is_keyframe && matches!(frame.kind, FrameKind::Video(_));
        if video_keyframe && !self.analyzed_up_to(frame.pts) {
            // Rendezvous: wait (bounded) for this keyframe's own analysis so
            // an arming trigger is retroactive to it — skipping the IDR
            // would leave the rest of the GOP undecodable.
            let mut rx = self.analyzed_tx.subscribe();
            let target = frame.pts;
            let wait = async {
                loop {
                    if rx.borrow_and_update().is_some_and(|p| p >= target) {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            };
            if tokio::time::timeout(VERDICT_WAIT_TIMEOUT, wait)
                .await
                .is_err()
            {
                // CV feed lagging or this keyframe was dropped from the ring:
                // hold the last verdict rather than stalling recording
                // further (keyframes.md loss policy).
                debug!(
                    camera = %self.camera,
                    pts_ms = frame.pts.as_millis(),
                    "no analysis for keyframe within deadline; holding last verdict"
                );
            }
        }
        Ok(self.verdict())
    }

    fn name(&self) -> &'static str {
        "luma_delta"
    }
}
