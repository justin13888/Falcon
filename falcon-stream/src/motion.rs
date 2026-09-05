//! Motion gating.
//!
//! The recorder optionally gates writes on whether anything is "happening"
//! in the scene. The default is to always record; configuring `motion_gating`
//! on a camera turns this on and selects [`LumaDeltaGate`], the production
//! gate ([stream/recording](../../docs/stream/recording.md) Design).

mod luma;
pub(crate) mod onvif;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{ZoneMask, rasterize_polygon};
use image::DynamicImage;
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, VideoCodec};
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

/// Bounded wait in [`LumaDeltaGate::decide`] for the analysis of the exact
/// keyframe being decided ([stream/recording] `LumaDeltaGate` rendezvous).
/// The trigger transition is retroactive to the triggering keyframe — an IDR
/// skipped before its verdict lands poisons the whole GOP — so `decide`
/// waits for that keyframe's analysis; the bound keeps the recording path
/// from being hostage to a stalled or lagging CV feed (keyframes.md D1). On
/// timeout the gate holds its last verdict.
pub const VERDICT_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Consecutive video-keyframe rendezvous timeouts — with **no** analysis
/// verdict having *ever* arrived on this gate — after which the gate latches
/// permanently open ([stream/recording] D11 fail-open latch). A gated camera
/// whose analysis feed never delivers a single verdict (a codec the selected
/// decode backend cannot decode, a crash-looping decoder, CV
/// misconfiguration) would otherwise hold its initial `Idle` verdict forever
/// and record **nothing** — the silent zero-footage failure a surveillance
/// recorder must never exhibit. Ten keyframes is seconds of stream at
/// realistic GOPs: long enough that a slow-starting CV feed doesn't trip it,
/// short enough that the footage lost before the latch is negligible.
pub const STARVATION_FAIL_OPEN_KEYFRAMES: u32 = 10;

/// Which stream codecs the process's selected CV decode backend can turn
/// into pixels for analysis, plus the backend's name for diagnostics.
/// Populated by the composition root from `KeyframeDecoder::supports`
/// (cv/pipeline.md "Codec capability", D7) and handed to each
/// [`LumaDeltaGate`]; the gate itself never touches `falcon-cv`. A camera
/// whose stream codec is absent from `codecs` can never receive an analysis
/// verdict, so the gate fails open on the first frame instead of waiting out
/// the starvation latch ([stream/recording] D11).
#[derive(Debug, Clone)]
pub struct AnalysisCapability {
    /// The selected decode backend's `name()` (e.g. `"openh264"`, `"nvdec"`).
    pub backend: String,
    /// The codecs that backend can decode.
    pub codecs: Vec<VideoCodec>,
}

impl AnalysisCapability {
    /// Whether the analysis backend can decode `codec` at all.
    #[must_use]
    pub fn supports(&self, codec: VideoCodec) -> bool {
        self.codecs.contains(&codec)
    }
}

/// Per-camera thresholds for [`LumaDeltaGate`], populated from the
/// `cameras.<label>.motion_*` config keys ([configuration](../../docs/configuration.md)).
#[derive(Debug, Clone)]
pub struct LumaDeltaConfig {
    /// Fraction of the (zone's) analysis pixels that must change before the
    /// zone fires (`motion_sensitivity`). With zones configured this is the
    /// inherited default a zone without its own `sensitivity` resolves to at
    /// wiring time; with no zones it is the implicit whole-frame zone's
    /// sensitivity.
    pub sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed
    /// (`motion_luma_threshold`); below it is sensor noise.
    pub luma_threshold: u8,
    /// Media time (PTS delta, never wall clock — recording.md D2) that must
    /// pass with no confirmed trigger before `Active` releases to `Idle`
    /// (`motion_cooldown_seconds`).
    pub cooldown: Duration,
    /// Named polygon zones (`cameras.<label>.zones`,
    /// [stream/recording] "Per-camera polygon zones"), sensitivities already
    /// resolved. Empty = one implicit zone covering the whole frame at
    /// [`Self::sensitivity`], reported under the `zone="frame"` metric
    /// label.
    pub zones: Vec<MotionZone>,
}

impl Default for LumaDeltaConfig {
    fn default() -> Self {
        Self {
            sensitivity: 0.02,
            luma_threshold: 12,
            cooldown: Duration::from_secs(10),
            zones: Vec::new(),
        }
    }
}

/// One named motion zone with its sensitivity resolved (a config zone
/// without an explicit `sensitivity` inherits the camera's
/// `motion_sensitivity` before it gets here). The polygon is kept in
/// normalized coordinates so masks can be rebuilt if the analysis
/// dimensions change (a source smaller than the analysis buffer, or a
/// resolution rollover); rasterization otherwise happens once, at gate
/// construction — never per frame.
#[derive(Debug, Clone)]
pub struct MotionZone {
    /// Zone label — the `zone` label on `falcon_motion_changed_fraction`.
    pub name: String,
    /// Fraction of the zone's pixels that must change for the zone to fire.
    pub sensitivity: f32,
    /// Polygon in normalized `[0, 1]` frame coordinates, origin top-left.
    pub polygon: Vec<[f64; 2]>,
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
    /// Per-zone bitmasks, parallel to `LumaDeltaConfig::zones` — rasterized
    /// once at gate construction (the standard analysis resolution) and
    /// rebuilt only if the analysis dimensions turn out to differ (a source
    /// smaller than the analysis buffer, or a resolution rollover). Empty
    /// when no zones are configured. Never rebuilt per frame.
    masks: Vec<ZoneMask>,
    /// Audio force-open deadline ([stream/recording] "Audio-triggered
    /// force-open"; cv/audio.md "Audio-triggered recording"): while
    /// `Instant::now()` is before it, `decide` returns `Record`
    /// unconditionally. `None` = no override. Wall-clock monotonic time, not
    /// media time — the sound event that arms it carries no PTS on this
    /// camera's media timeline. `tokio::time::Instant` (identical to a std
    /// `Instant` in production) so tests drive the window on the paused
    /// virtual clock instead of racing real sleeps.
    forced_open_until: Option<tokio::time::Instant>,
    /// Fail-open latch ([stream/recording] D11): `true` once the gate has
    /// concluded its analysis feed can never (or does never) deliver a
    /// verdict — the camera's codec is un-analyzable on the selected decode
    /// backend, or [`STARVATION_FAIL_OPEN_KEYFRAMES`] keyframe rendezvous
    /// timed out with no verdict ever arriving. While set, `decide` returns
    /// `Record` unconditionally. One-way for the gate's lifetime: a chain
    /// rebuild or reconnect-supervisor restart builds a fresh gate.
    fail_open: bool,
    /// Consecutive video-keyframe rendezvous timeouts observed while no
    /// analysis verdict has ever arrived; drives the starvation half of the
    /// fail-open latch. Irrelevant once any verdict lands.
    starvation_timeouts: u32,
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
        let (analyzed_tx, _rx) = watch::channel(None);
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
                forced_open_until: None,
                fail_open: false,
                starvation_timeouts: 0,
            }),
            analyzed_tx,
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
        drop(guard);
        // Publish after the state update so a decide() woken by this send
        // observes the verdict this keyframe produced.
        self.analyzed_tx.send_replace(Some(pts));
    }

    /// Zoneless analysis path ([stream/recording] `LumaDeltaGate` steps
    /// 2–5 with the implicit whole-frame zone): per-pixel delta over the
    /// whole buffer, then SSIM refinement over the changed windows.
    fn analyze_whole_frame(&self, baseline: &LumaFrame, current: &LumaFrame, active: bool) -> bool {
        let delta = luma::pixel_delta(baseline, current, self.config.luma_threshold);
        let fraction = delta.changed_fraction();
        gauge!("falcon_motion_changed_fraction",
            "camera" => self.camera.clone(), "zone" => "frame")
        .set(f64::from(fraction));
        let sensitivity = if active {
            self.config.sensitivity * ACTIVE_SENSITIVITY_FACTOR
        } else {
            self.config.sensitivity
        };
        if fraction < sensitivity {
            return false;
        }
        // SSIM refinement over the 8x8 windows that contain changed
        // pixels: a uniform illumination step changes *every* window
        // while preserving local structure (SSIM near 1.0, rejected);
        // a subject destroys structure exactly in the windows it
        // touches (SSIM far below, confirmed). Restricting the mean
        // to changed windows keeps a person at 2% of the frame from
        // being diluted to SSIM ~1.0 by the untouched 98%.
        let confirm_below = if active {
            SSIM_CONFIRM_ACTIVE
        } else {
            SSIM_CONFIRM_IDLE
        };
        let ssim = luma::mean_ssim_changed_windows(baseline, current, self.config.luma_threshold);
        ssim.is_some_and(|s| s < confirm_below)
    }

    /// Zoned analysis path ([stream/recording] "Per-camera polygon zones"):
    /// one per-pixel delta pass, then per-zone counting against the
    /// precomputed masks. A pixel outside every zone is ignored entirely —
    /// not counted as changed and not counted in any denominator. Each
    /// zone's `changed_fraction` is its changed in-mask pixels over its mask
    /// size; a zone fires at its own sensitivity, any firing zone makes the
    /// frame a candidate, and SSIM refinement is restricted to the changed
    /// windows inside firing zones.
    fn analyze_zones(
        &self,
        baseline: &LumaFrame,
        current: &LumaFrame,
        masks: &[ZoneMask],
        active: bool,
    ) -> bool {
        let changed = luma::changed_map(baseline, current, self.config.luma_threshold);
        let (width, _) = current.dimensions();
        let mut firing: Vec<&ZoneMask> = Vec::new();
        for (zone, mask) in self.config.zones.iter().zip(masks) {
            let changed_in_zone = changed
                .iter()
                .zip(mask.as_slice())
                .filter(|&(&c, &m)| c && m)
                .count() as u32;
            let total = mask.inside_count();
            let fraction = if total == 0 {
                // Possible only for masks re-rasterized at smaller-than-
                // standard analysis dimensions (load validation guarantees a
                // non-empty mask at the standard resolution): the zone
                // cannot fire at this resolution.
                0.0
            } else {
                changed_in_zone as f32 / total as f32
            };
            gauge!("falcon_motion_changed_fraction",
                "camera" => self.camera.clone(), "zone" => zone.name.clone())
            .set(f64::from(fraction));
            let sensitivity = if active {
                zone.sensitivity * ACTIVE_SENSITIVITY_FACTOR
            } else {
                zone.sensitivity
            };
            if total > 0 && fraction >= sensitivity {
                firing.push(mask);
            }
        }
        if firing.is_empty() {
            return false;
        }
        let confirm_below = if active {
            SSIM_CONFIRM_ACTIVE
        } else {
            SSIM_CONFIRM_IDLE
        };
        let ssim = luma::mean_ssim_windows_matching(baseline, current, |x, y| {
            changed
                .get((y as usize) * (width as usize) + (x as usize))
                .copied()
                .unwrap_or(false)
                && firing.iter().any(|m| m.contains(x, y))
        });
        ssim.is_some_and(|s| s < confirm_below)
    }

    /// Force the gate open for `cooldown` from now ([stream/recording]
    /// "Audio-triggered force-open"): while the window is armed, `decide`
    /// records unconditionally. A **one-way, non-blocking** override — this
    /// call can open the gate and do nothing else: it cannot close it,
    /// cannot block it, and cannot fail. A further call re-arms the window
    /// from the new instant (replace, not accumulate). When the window
    /// expires the gate returns to its normal visual decision with no state
    /// carried over — the luma analysis kept running throughout.
    pub fn force_open(&self, cooldown: Duration) {
        let until = tokio::time::Instant::now() + cooldown;
        self.state.lock().forced_open_until = Some(until);
        debug!(camera = %self.camera, cooldown_ms = cooldown.as_millis(),
            "motion gate forced open by sound event");
    }

    /// Whether this gate has latched fail-open because analysis can never
    /// produce a verdict for the camera ([stream/recording] D11) — an
    /// undecodable codec on the selected backend, or verdict starvation.
    ///
    /// Public so a composite gate can hand the decision to a *different*
    /// sensor once this one is known blind, rather than accepting the
    /// fail-open's unconditional recording as final
    /// ([`crate::OnvifBackedGate`]).
    #[must_use]
    pub fn analysis_unavailable(&self) -> bool {
        self.state.lock().fail_open
    }

    /// Whether the audio force-open window is currently armed.
    fn forced_open(&self) -> bool {
        self.state
            .lock()
            .forced_open_until
            .is_some_and(|until| tokio::time::Instant::now() < until)
    }

    fn verdict(&self) -> MotionDecision {
        let state = self.state.lock();
        if state.fail_open || state.active {
            MotionDecision::Record
        } else {
            MotionDecision::Skip
        }
    }

    /// Fail-open latch entry check ([stream/recording] D11), run first on
    /// every `decide`. Returns `true` — record unconditionally — when the
    /// latch is already set, or sets it now because `frame`'s codec is
    /// un-analyzable on the selected decode backend (the analysis feed can
    /// never produce a verdict for this camera). The latch transition is
    /// edge-triggered: exactly one WARN and one
    /// `falcon_motion_gate_fail_open_total` increment, never a per-frame
    /// storm.
    fn check_fail_open(&self, frame: &MediaFrame) -> bool {
        let mut state = self.state.lock();
        if state.fail_open {
            return true;
        }
        let FrameKind::Video(codec) = frame.kind else {
            return false;
        };
        let Some(capability) = &self.analysis_capability else {
            return false;
        };
        if capability.supports(codec) {
            return false;
        }
        state.fail_open = true;
        counter!("falcon_motion_gate_fail_open_total",
            "camera" => self.camera.clone(), "reason" => "unsupported_codec")
        .increment(1);
        warn!(
            camera = %self.camera,
            codec = codec.as_str(),
            backend = %capability.backend,
            "MOTION GATE FAIL-OPEN: this camera's stream codec cannot be decoded by the \
             selected CV decode backend, so the motion gate can never receive an analysis \
             verdict. Motion gating disabled; recording continuously (fail-open, \
             stream/recording.md D11). Remedy: an NVDEC-capable GPU via `decode.backend` and \
             the CUDA image (cv/pipeline.md D7), or set `motion_gating = false` to make \
             continuous recording explicit"
        );
        true
    }

    /// A video keyframe's verdict rendezvous timed out. If **no** analysis
    /// verdict has ever arrived on this gate, count it toward the starvation
    /// half of the fail-open latch ([stream/recording] D11); at
    /// [`STARVATION_FAIL_OPEN_KEYFRAMES`] consecutive timeouts the gate
    /// latches open — a starved gate must record, not hold `Idle` forever.
    /// A gate that has ever seen a verdict is lagging, not starved: the
    /// hold-last-verdict policy stands and nothing is counted.
    fn note_verdict_timeout(&self) {
        if self.analyzed_tx.borrow().is_some() {
            return;
        }
        let mut state = self.state.lock();
        if state.fail_open {
            return;
        }
        state.starvation_timeouts += 1;
        if state.starvation_timeouts < STARVATION_FAIL_OPEN_KEYFRAMES {
            return;
        }
        state.fail_open = true;
        counter!("falcon_motion_gate_fail_open_total",
            "camera" => self.camera.clone(), "reason" => "starvation")
        .increment(1);
        warn!(
            camera = %self.camera,
            keyframe_timeouts = STARVATION_FAIL_OPEN_KEYFRAMES,
            "MOTION GATE FAIL-OPEN: no analysis verdict has ever arrived for this camera \
             (unsupported codec, decoder failure, or CV misconfiguration — see the \
             cv:camera health component and falcon-cv logs). Motion gating disabled; \
             recording continuously until this camera's chain restarts (fail-open beats \
             fail-silent for a surveillance recorder, stream/recording.md D11)"
        );
    }

    /// Whether the analysis side has already covered `pts`.
    fn analyzed_up_to(&self, pts: Duration) -> bool {
        self.analyzed_tx.borrow().is_some_and(|p| p >= pts)
    }
}

/// Rebuild the per-zone masks iff the analysis dimensions changed since
/// they were rasterized — a source smaller than the standard analysis
/// buffer, or a mid-stream resolution rollover. Both are rare, edge-
/// triggered events; steady state never re-rasterizes ([stream/recording]
/// "Rasterized once at config load, never per frame").
fn rebuild_masks_if_stale(zones: &[MotionZone], masks: &mut Vec<ZoneMask>, dims: (u32, u32)) {
    let (width, height) = dims;
    let stale = masks.len() != zones.len()
        || masks
            .first()
            .is_some_and(|m| m.width() != width || m.height() != height);
    if stale {
        *masks = zones
            .iter()
            .map(|z| rasterize_polygon(&z.polygon, width, height))
            .collect();
    }
}

#[async_trait]
impl MotionGate for LumaDeltaGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        // Fail-open latch ([stream/recording] D11): a gate whose analysis
        // feed can never (or does never) deliver a verdict records
        // unconditionally — no rendezvous wait — so a starved gated camera
        // degrades to continuous recording, never to zero footage.
        if self.check_fail_open(frame) {
            return Ok(MotionDecision::Record);
        }
        // Audio force-open ([stream/recording] "Audio-triggered force-open"):
        // while armed the gate records unconditionally — no rendezvous wait,
        // no visual consultation. Expiry simply falls through to the normal
        // decision below.
        if self.forced_open() {
            return Ok(MotionDecision::Record);
        }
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
                // further (keyframes.md loss policy). A gate that has never
                // seen any verdict at all counts this toward the starvation
                // fail-open latch ([stream/recording] D11).
                self.note_verdict_timeout();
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
