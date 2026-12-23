//! Y-plane motion regions: where in a frame inference should look
//! (adr/0011-cpu-only-analysis.pkl,
//! adr/0059-detector-regions-from-tracks-and-motion-gated-on.pkl).
//!
//! Each sampled frame's luma is averaged down to about
//! [`frame_height`](MotionRegionConfig::frame_height) rows and compared with
//! a slow running-average background. Pixels that differ by more than a
//! contrast-adjusted threshold mark grid cells active, 8-connected active
//! cells form components, and each component's bounding box is one motion
//! box. [`select`] then chooses the regions to infer from those boxes and
//! the tracked objects.
//!
//! What is not motion is kept from waking inference (adr/0058): a frame
//! where most of the image changed at once (lights on, IR switch) starts
//! the background over, nothing is reported while it calibrates, change
//! that stays put is absorbed into it, and change must last a few frames
//! before it is reported.

use std::time::Duration;

use super::frame::{PixelRect, YuvFrame};

mod background;
mod geometry;
mod select;

use background::{Background, Plane};
use geometry::components;
pub(crate) use geometry::full_frame_tiles;
pub use select::RegionTargets;
use select::select_regions;
pub(crate) use select::{overlaps, rect_of};

/// Smallest share of the frame's cells that must be unmasked for a change
/// over most of them to be taken as lighting. In less than this, such as a
/// doorway left by a large mask, one person can fill most of what is seen.
const MIN_LIGHTSWITCH_VIEW: f32 = 0.2;

/// Tuning for [`MotionRegionDetector`]. Times are media time, so they hold
/// at any analysis rate.
#[derive(Debug, Clone)]
pub struct MotionRegionConfig {
    /// Smallest per-pixel luma difference from the background that may count
    /// as change (the camera's `motion_luma_threshold`).
    pub luma_threshold: u8,
    /// Rows a frame is averaged down to, as near as an integer factor comes
    /// (`detection.motion_frame_height`). Smaller frames are not enlarged.
    pub frame_height: u32,
    /// Raise the threshold with the scene's contrast and ignore change
    /// beyond its light and dark extremes
    /// (`detection.motion_contrast_normalization`).
    pub normalize_contrast: bool,
    /// How long the background is learnt, reporting nothing, at the start
    /// and after a reset (`detection.motion_calibration`). At zero only the
    /// first frame is.
    pub calibration: Duration,
    /// Change that stays this long without a break becomes background
    /// (`detection.motion_static_time`).
    pub static_time: Duration,
    /// Consecutive frames with motion before it is reported
    /// (`detection.motion_min_frames`).
    pub min_frames: u32,
    /// Grid cell side, in analysed pixels.
    pub cell: u32,
    /// Fraction of a cell's pixels that must change for the cell to count.
    pub cell_fraction: f32,
    /// Components smaller than this fraction of the frame are noise.
    pub min_area_fraction: f32,
    /// Time constant with which the background follows unchanged pixels.
    pub background_time: Duration,
    /// Share of the unmasked cells that must be active at once for the
    /// change to be lighting, not motion, and the background to start over
    /// (`detection.motion_lightswitch_fraction`). With under a fifth of the
    /// frame unmasked, every change is motion.
    pub lightswitch_fraction: f32,
    /// Smallest region side in frame pixels: the detector's input size, so
    /// a crop is downscaled or kept, never upscaled.
    pub min_side: u32,
    /// A region's side over the longest side of what it holds: the margin
    /// that gives the detector context around an object.
    pub region_scale: f32,
    /// Most regions one frame yields.
    pub max_regions: usize,
}

impl Default for MotionRegionConfig {
    fn default() -> Self {
        Self {
            luma_threshold: 12,
            frame_height: 100,
            normalize_contrast: true,
            calibration: Duration::from_secs(1),
            static_time: Duration::from_secs(10),
            min_frames: 2,
            cell: 4,
            cell_fraction: 0.1,
            min_area_fraction: 0.0005,
            background_time: Duration::from_secs(20),
            lightswitch_fraction: 0.6,
            min_side: 320,
            region_scale: 1.35,
            max_regions: 3,
        }
    }
}

/// Running-background motion detector for one camera.
#[derive(Debug)]
pub struct MotionRegionDetector {
    config: MotionRegionConfig,
    /// `None` until the first frame, and after a reset.
    background: Option<Background>,
    /// Media time since the background was last started over.
    learnt_for: Duration,
    last_pts: Option<Duration>,
    /// Consecutive frames, up to the last one, that had motion.
    motion_frames: u32,
    /// See [`MotionRegionDetector::motion_area`].
    motion_area: f32,
    lightswitch_resets: u64,
}

impl MotionRegionDetector {
    #[must_use]
    pub fn new(config: MotionRegionConfig) -> Self {
        Self {
            config,
            background: None,
            learnt_for: Duration::ZERO,
            last_pts: None,
            motion_frames: 0,
            motion_area: 0.0,
            lightswitch_resets: 0,
        }
    }

    /// The boxes holding motion in `frame`, in frame pixels; [`Self::regions`]
    /// turns them into regions to infer. Frames are given in presentation
    /// order.
    pub fn detect(&mut self, frame: &YuvFrame) -> Vec<PixelRect> {
        self.detect_masked(frame, None)
    }

    /// [`Self::detect`] on a frame whose `masked` pixels, one row-major flag
    /// each, were blanked. They never change, so they are left out of the
    /// share of the frame a lighting change must reach. The flags are read
    /// when the background starts over and must not change in between.
    pub(crate) fn detect_masked(
        &mut self,
        frame: &YuvFrame,
        masked: Option<&[bool]>,
    ) -> Vec<PixelRect> {
        self.motion_area = 0.0;
        let plane = Plane::of(frame, self.config.frame_height);
        let elapsed = self
            .last_pts
            .replace(frame.pts())
            .map_or(Duration::ZERO, |last| frame.pts().saturating_sub(last));
        let Some(background) = self.background.as_mut().filter(|b| b.fits(frame)) else {
            self.start_over(frame, &plane, masked);
            return Vec::new();
        };

        let changed = background.compare(
            &plane,
            self.config.luma_threshold,
            self.config.normalize_contrast,
        );
        let grid = CellGrid::new(
            &plane,
            background.visible(),
            &changed,
            self.config.cell,
            self.config.cell_fraction,
        );
        if grid.is_lightswitch(self.config.lightswitch_fraction) {
            self.lightswitch_resets += 1;
            self.start_over(frame, &plane, masked);
            return Vec::new();
        }
        self.learnt_for = self.learnt_for.saturating_add(elapsed);
        if self.learnt_for < self.config.calibration {
            background.calibrate(&plane);
            return Vec::new();
        }
        background.follow(
            &plane,
            &changed,
            self.learnt_for,
            elapsed,
            self.config.background_time,
            self.config.static_time,
        );

        let (boxes, motion_area) = self.boxes(&grid, frame.width(), frame.height());
        if boxes.is_empty() {
            self.motion_frames = 0;
            return Vec::new();
        }
        self.motion_frames = self.motion_frames.saturating_add(1);
        if self.motion_frames < self.config.min_frames {
            return Vec::new();
        }
        self.motion_area = motion_area;
        boxes
    }

    /// The share of the last frame's unmasked cells that moved, 0 to 1: the
    /// active cells in the boxes [`Self::detect`] returned for it, so 0 when
    /// it returned none.
    #[must_use]
    pub fn motion_area(&self) -> f32 {
        self.motion_area
    }

    /// The regions to infer for `targets` in a `width` x `height` frame: at
    /// most `max_regions`, each inside the frame.
    #[must_use]
    pub fn regions(&self, targets: &RegionTargets<'_>, width: u32, height: u32) -> Vec<PixelRect> {
        select_regions(&self.config, targets, width, height)
    }

    /// Forget the background, e.g. after the stream reconnects.
    pub fn reset(&mut self) {
        self.background = None;
    }

    /// How many times a lighting change has started the background over.
    #[must_use]
    pub fn lightswitch_resets(&self) -> u64 {
        self.lightswitch_resets
    }

    fn start_over(&mut self, frame: &YuvFrame, plane: &Plane, masked: Option<&[bool]>) {
        self.background = Some(Background::seed(frame, plane, masked));
        self.learnt_for = Duration::ZERO;
        self.motion_frames = 0;
    }

    /// The frame-pixel boxes of the grid's components, without the ones too
    /// small to matter, and the share of the visible cells active in them.
    fn boxes(&self, grid: &CellGrid, width: u32, height: u32) -> (Vec<PixelRect>, f32) {
        let cell_px = grid.cell_px;
        let min_area = (self.config.min_area_fraction * (width * height) as f32) as u64;
        let mut kept = Vec::new();
        let mut boxes = Vec::new();
        for (c0, r0, c1, r1) in components(&grid.active, grid.cols, grid.rows) {
            let rect = PixelRect::new(
                c0 * cell_px,
                r0 * cell_px,
                (c1 + 1 - c0) * cell_px,
                (r1 + 1 - r0) * cell_px,
            )
            .clamp_to(width, height);
            if !rect.is_empty() && rect.area() >= min_area.max(1) {
                kept.push((c0, r0, c1, r1));
                boxes.push(rect);
            }
        }
        (boxes, grid.active_share(&kept))
    }
}

/// Which cells of a coarse grid over the analysed frame changed.
struct CellGrid {
    cols: u32,
    rows: u32,
    /// Cell side in frame pixels.
    cell_px: u32,
    active: Vec<bool>,
    /// Cells holding at least one unmasked pixel.
    visible: usize,
}

impl CellGrid {
    fn new(plane: &Plane, visible: &[bool], changed: &[bool], cell: u32, fraction: f32) -> Self {
        let cell = cell.max(1);
        let (cols, rows) = (plane.width.div_ceil(cell), plane.height.div_ceil(cell));
        // Changed, visible and total pixels of each cell.
        let mut counts = vec![(0u32, 0u32, 0u32); (cols * rows) as usize];
        for (i, (changed, visible)) in changed.iter().zip(visible).enumerate() {
            let (x, y) = (i as u32 % plane.width, i as u32 / plane.width);
            if let Some(count) = counts.get_mut(((y / cell) * cols + x / cell) as usize) {
                count.0 += u32::from(*changed);
                count.1 += u32::from(*visible);
                count.2 += 1;
            }
        }
        Self {
            cols,
            rows,
            cell_px: cell * plane.step,
            active: counts
                .iter()
                .map(|(changed, _, total)| {
                    *changed > 0 && *changed as f32 >= fraction * *total as f32
                })
                .collect(),
            visible: counts.iter().filter(|(_, visible, _)| *visible > 0).count(),
        }
    }

    /// The share of the visible cells that are active and inside one of
    /// `boxes`, given as (first column, first row, last column, last row).
    fn active_share(&self, boxes: &[(u32, u32, u32, u32)]) -> f32 {
        let moving = self
            .active
            .iter()
            .enumerate()
            .filter(|(i, active)| {
                let (c, r) = (*i as u32 % self.cols, *i as u32 / self.cols);
                **active
                    && boxes.iter().any(|(c0, r0, c1, r1)| {
                        (*c0..=*c1).contains(&c) && (*r0..=*r1).contains(&r)
                    })
            })
            .count();
        (moving as f32 / self.visible.max(1) as f32).min(1.0)
    }

    /// Whether at least `fraction` of the visible cells are active, and
    /// enough of the frame is visible for that to mean lighting.
    fn is_lightswitch(&self, fraction: f32) -> bool {
        let active = self.active.iter().filter(|a| **a).count();
        let visible = self.visible as f32;
        visible >= MIN_LIGHTSWITCH_VIEW * self.active.len() as f32
            && active as f32 >= fraction * visible
    }
}

#[cfg(test)]
mod tests;
