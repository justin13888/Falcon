//! Motion gating.
//!
//! A camera in motion mode marks each chunk by whether anything is
//! "happening" in the scene, and retention keeps or discards the chunk on
//! that mark (adr/0044); the recorder writes every frame either way.
//! [`LumaDeltaGate`] is the production gate
//! ([stream/recording](../../docs/stream/recording.md) Design).

mod luma;
pub(crate) mod onvif;
#[cfg(test)]
mod tests;
mod windows;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{ZoneMask, rasterize_polygon};
use image::DynamicImage;
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tracing::{debug, warn};

use falcon_media::{FrameKind, MediaFrame, VideoCodec};
use falcon_media::{MotionDecision, MotionGate, StreamError};
use luma::LumaFrame;
use windows::ArrivalWindows;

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

/// Which stream codecs the process's selected CV decode backend can turn
/// into pixels for analysis, plus the backend's name for diagnostics.
/// Populated by the composition root from `KeyframeDecoder::supports`
/// (cv/pipeline.md "Codec capability", D7) and handed to each
/// [`LumaDeltaGate`]; the gate itself never touches the decoder. A camera
/// whose stream codec is absent from `codecs` can never receive an analysis
/// verdict, so the gate fails open on the first frame instead of waiting out
/// the starvation latch ([stream/recording] D11).
#[derive(Debug, Clone)]
pub struct AnalysisCapability {
    /// The decode backend's `name()` (`"openh264"`).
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

    /// Force the gate open for frames that arrive within `cooldown` of `at`
    /// ([stream/recording] "Audio-triggered force-open"): `decide` records
    /// every frame whose `received_at` falls in `[at, at + cooldown)`
    /// unconditionally, however late the recorder reaches it. A **one-way,
    /// non-blocking** override — this call can open the gate and do nothing
    /// else: it cannot close it, cannot block it, and cannot fail. A further
    /// call adds its own window, extending one it overlaps; it never shortens
    /// or erases one a lagging recorder has yet to reach. Outside every
    /// window the gate makes its normal visual decision with no state
    /// carried over — the luma analysis kept running throughout.
    pub fn force_open(&self, at: jiff::Timestamp, cooldown: Duration) {
        self.state
            .lock()
            .forced_open
            .add(at, windows::after(at, cooldown));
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

    /// Whether `frame` arrived inside an audio force-open window.
    fn forced_open(&self, frame: &MediaFrame) -> bool {
        self.state.lock().forced_open.contains(frame.received_at)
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
             stream/recording.md D11). Remedy: configure the camera's stream as H.264, the only \
             codec analysis decodes (adr/0013), or set the camera's recording mode to \
             continuous to make continuous recording explicit"
        );
        true
    }

    /// A video keyframe was decided before its analysis arrived. If **no**
    /// analysis verdict has ever arrived on this gate, count it toward the
    /// starvation half of the fail-open latch ([stream/recording] D11); at
    /// [`STARVATION_FAIL_OPEN_KEYFRAMES`] such keyframes the gate latches
    /// open — a starved gate must record, not hold `Idle` forever. A gate
    /// that has ever seen a verdict is lagging, not starved: the
    /// hold-last-verdict policy stands and nothing is counted.
    fn note_unanalyzed_keyframe(&self) {
        let mut state = self.state.lock();
        if state.fail_open || state.last_analyzed_pts.is_some() {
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
             cv:camera health component and falcon-vision logs). Motion gating disabled; \
             recording continuously until this camera's chain restarts (fail-open beats \
             fail-silent for a surveillance recorder, stream/recording.md D11)"
        );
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

    /// The verdict for `frame`, without waiting for its analysis.
    fn verdict_for(&self, frame: &MediaFrame) -> MotionDecision {
        // Fail-open latch ([stream/recording] D11): a gate whose analysis
        // feed can never (or does never) deliver a verdict records
        // unconditionally, so a starved gated camera degrades to continuous
        // recording, never to zero footage.
        if self.check_fail_open(frame) {
            return MotionDecision::Record;
        }
        // Audio force-open ([stream/recording] "Audio-triggered
        // force-open"): a frame that arrived inside a window records
        // unconditionally, with no visual consultation, however far the
        // write queue has let the recorder lag behind its arrival. Outside
        // every window it falls through to the normal decision below.
        if self.forced_open(frame) {
            return MotionDecision::Record;
        }
        let video_keyframe = frame.is_keyframe && matches!(frame.kind, FrameKind::Video(_));
        if video_keyframe && !self.analyzed_up_to(frame.pts) {
            // Analysis has not reached this keyframe: hold the last verdict
            // (a trigger found later is late motion), and count a gate that
            // has never had a verdict toward the starvation latch.
            self.note_unanalyzed_keyframe();
            debug!(
                camera = %self.camera,
                pts_ms = frame.pts.as_millis(),
                "no analysis for keyframe yet; holding last verdict"
            );
        }
        self.verdict()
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
