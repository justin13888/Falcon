//! Y-plane motion regions: where in a frame inference should look
//! (adr/0011-cpu-only-analysis.pkl).
//!
//! Each sampled frame's luma is averaged down to about
//! [`frame_height`](MotionRegionConfig::frame_height) rows and compared with
//! a slow running-average background. Pixels that differ by more than a
//! contrast-adjusted threshold mark grid cells active, 8-connected active
//! cells form components, and each component becomes a square region at
//! least the detector's input size, so the crop it yields is never upscaled.
//! Overlapping regions merge, and the closest pairs merge until at most
//! `max_regions` remain.
//!
//! What is not motion is kept from waking inference (adr/0058): a frame
//! where most of the image changed at once (lights on, IR switch) starts
//! the background over, nothing is reported while it calibrates, change
//! that stays put is absorbed into it, and change must last a few frames
//! before it yields a region.

use std::time::Duration;

use super::frame::{PixelRect, YuvFrame};

mod background;

use background::{Background, Plane};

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
    /// Consecutive frames with motion before regions are reported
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
    /// (`detection.motion_lightswitch_fraction`).
    pub lightswitch_fraction: f32,
    /// Smallest region side in frame pixels: the detector's input size, so
    /// a crop is downscaled or kept, never upscaled.
    pub min_side: u32,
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
            lightswitch_resets: 0,
        }
    }

    /// Regions with motion in `frame`, in frame pixels. Frames are given in
    /// presentation order.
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
        if grid.active_share() >= self.config.lightswitch_fraction {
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

        let boxes = self.boxes(&grid, frame.width(), frame.height());
        if boxes.is_empty() {
            self.motion_frames = 0;
            return Vec::new();
        }
        self.motion_frames = self.motion_frames.saturating_add(1);
        if self.motion_frames < self.config.min_frames {
            return Vec::new();
        }
        merge_regions(
            boxes,
            self.config.min_side,
            self.config.max_regions,
            frame.width(),
            frame.height(),
        )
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
    /// small to matter.
    fn boxes(&self, grid: &CellGrid, width: u32, height: u32) -> Vec<PixelRect> {
        let cell_px = grid.cell_px;
        let min_area = (self.config.min_area_fraction * (width * height) as f32) as u64;
        components(&grid.active, grid.cols, grid.rows)
            .into_iter()
            .map(|(c0, r0, c1, r1)| {
                PixelRect::new(
                    c0 * cell_px,
                    r0 * cell_px,
                    (c1 + 1 - c0) * cell_px,
                    (r1 + 1 - r0) * cell_px,
                )
                .clamp_to(width, height)
            })
            .filter(|b| !b.is_empty() && b.area() >= min_area.max(1))
            .collect()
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

    /// Active cells as a share of the visible ones.
    fn active_share(&self) -> f32 {
        let active = self.active.iter().filter(|a| **a).count();
        active as f32 / self.visible.max(1) as f32
    }
}

/// Bounding cell boxes `(col0, row0, col1, row1)` of the 8-connected
/// components of `active`.
fn components(active: &[bool], cols: u32, rows: u32) -> Vec<(u32, u32, u32, u32)> {
    let mut seen = vec![false; active.len()];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for start in 0..active.len() {
        if !active.get(start).copied().unwrap_or(false) || seen.get(start).copied().unwrap_or(true)
        {
            continue;
        }
        let (mut c0, mut r0, mut c1, mut r1) = (u32::MAX, u32::MAX, 0, 0);
        stack.push(start);
        if let Some(s) = seen.get_mut(start) {
            *s = true;
        }
        while let Some(idx) = stack.pop() {
            let (c, r) = (idx as u32 % cols, idx as u32 / cols);
            (c0, r0, c1, r1) = (c0.min(c), r0.min(r), c1.max(c), r1.max(r));
            for dr in -1i64..=1 {
                for dc in -1i64..=1 {
                    let (nc, nr) = (i64::from(c) + dc, i64::from(r) + dr);
                    if nc < 0 || nr < 0 || nc >= i64::from(cols) || nr >= i64::from(rows) {
                        continue;
                    }
                    let n = (nr * i64::from(cols) + nc) as usize;
                    if active.get(n).copied().unwrap_or(false)
                        && let Some(s) = seen.get_mut(n)
                        && !*s
                    {
                        *s = true;
                        stack.push(n);
                    }
                }
            }
        }
        out.push((c0, r0, c1, r1));
    }
    out
}

/// The square of side at least `min_side` centred on `rect`, shifted to lie
/// inside the frame; a frame smaller than the side bounds it.
fn square_around(rect: PixelRect, min_side: u32, width: u32, height: u32) -> PixelRect {
    let side = rect.width.max(rect.height).max(min_side);
    let (w, h) = (side.min(width), side.min(height));
    let cx = rect.x + rect.width / 2;
    let cy = rect.y + rect.height / 2;
    let x = cx.saturating_sub(w / 2).min(width - w);
    let y = cy.saturating_sub(h / 2).min(height - h);
    PixelRect::new(x, y, w, h)
}

fn overlaps(a: &PixelRect, b: &PixelRect) -> bool {
    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
}

/// Square each box, merge overlapping squares, then merge the pair whose
/// union is smallest until at most `max_regions` remain.
pub(crate) fn merge_regions(
    boxes: Vec<PixelRect>,
    min_side: u32,
    max_regions: usize,
    width: u32,
    height: u32,
) -> Vec<PixelRect> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let mut regions: Vec<PixelRect> = boxes
        .into_iter()
        .map(|b| square_around(b, min_side, width, height))
        .collect();
    loop {
        let mut merged = false;
        'outer: for i in 0..regions.len() {
            for j in (i + 1)..regions.len() {
                if let (Some(a), Some(b)) = (regions.get(i), regions.get(j))
                    && overlaps(a, b)
                {
                    let union = square_around(a.union(b), min_side, width, height);
                    regions.swap_remove(j);
                    if let Some(slot) = regions.get_mut(i) {
                        *slot = union;
                    }
                    merged = true;
                    break 'outer;
                }
            }
        }
        if merged {
            continue;
        }
        if regions.len() <= max_regions.max(1) {
            break;
        }
        // Merge the pair whose union is smallest.
        let mut best: Option<(usize, usize, u64)> = None;
        for i in 0..regions.len() {
            for j in (i + 1)..regions.len() {
                if let (Some(a), Some(b)) = (regions.get(i), regions.get(j)) {
                    let area = a.union(b).area();
                    if best.is_none_or(|(_, _, best_area)| area < best_area) {
                        best = Some((i, j, area));
                    }
                }
            }
        }
        let Some((i, j, _)) = best else { break };
        let union = match (regions.get(i), regions.get(j)) {
            (Some(a), Some(b)) => square_around(a.union(b), min_side, width, height),
            _ => break,
        };
        regions.swap_remove(j);
        if let Some(slot) = regions.get_mut(i) {
            *slot = union;
        }
    }
    regions.sort_by_key(|r| (r.y, r.x));
    regions
}

/// Square tiles covering the whole frame, for a frame with no motion
/// regions of its own (adr/0035): the fewest tiles of the largest side
/// that keeps the count within `max_regions`, each side at least
/// `min_side` so no crop is upscaled. Tiles on the right and bottom edges
/// shift inward and overlap rather than run off the frame; a frame
/// smaller than a tile bounds it. An object in an overlap or across a
/// seam is reported once: the scheduler folds its copies
/// (`merge_across_regions`).
pub(crate) fn full_frame_tiles(
    width: u32,
    height: u32,
    min_side: u32,
    max_regions: usize,
) -> Vec<PixelRect> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let count = |side: u32| width.div_ceil(side) as usize * height.div_ceil(side) as usize;
    let longest = width.max(height);
    let mut side = min_side.clamp(1, longest);
    // Widen to the next side that removes a column or a row until the
    // count fits; at `longest` the count is one.
    while count(side) > max_regions.max(1) && side < longest {
        let fewer_cols = width.div_ceil(width.div_ceil(side).saturating_sub(1).max(1));
        let fewer_rows = height.div_ceil(height.div_ceil(side).saturating_sub(1).max(1));
        let next = [fewer_cols, fewer_rows]
            .into_iter()
            .filter(|s| *s > side)
            .min()
            .unwrap_or(longest);
        side = next.min(longest);
    }
    let (tw, th) = (side.min(width), side.min(height));
    let mut tiles = Vec::with_capacity(count(side));
    for row in 0..height.div_ceil(side) {
        for col in 0..width.div_ceil(side) {
            let x = (col * side).min(width - tw);
            let y = (row * side).min(height - th);
            tiles.push(PixelRect::new(x, y, tw, th));
        }
    }
    tiles
}

#[cfg(test)]
mod tests;
