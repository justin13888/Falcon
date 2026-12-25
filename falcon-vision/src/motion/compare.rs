//! Comparing two keyframes, over the whole frame or zone by zone.

use falcon_core::{ZoneMask, rasterize_polygon};
use falcon_media::{FrameKind, MediaFrame, MotionDecision};
use metrics::gauge;
use tracing::debug;

use super::config::MotionZone;
use super::luma::LumaFrame;
use super::{
    ACTIVE_SENSITIVITY_FACTOR, LumaDeltaGate, SSIM_CONFIRM_ACTIVE, SSIM_CONFIRM_IDLE, luma,
};

impl LumaDeltaGate {
    /// Zoneless analysis path ([stream/recording] `LumaDeltaGate` steps
    /// 2–5 with the implicit whole-frame zone): per-pixel delta over the
    /// whole buffer, then SSIM refinement over the changed windows.
    pub(super) fn analyze_whole_frame(
        &self,
        baseline: &LumaFrame,
        current: &LumaFrame,
        active: bool,
    ) -> bool {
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
    pub(super) fn analyze_zones(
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

    /// The verdict for `frame`, without waiting for its analysis.
    pub(super) fn verdict_for(&self, frame: &MediaFrame) -> MotionDecision {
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
pub(super) fn rebuild_masks_if_stale(
    zones: &[MotionZone],
    masks: &mut Vec<ZoneMask>,
    dims: (u32, u32),
) {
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
