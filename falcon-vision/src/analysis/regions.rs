//! Y-plane motion regions: where in a frame inference should look
//! (adr/0011-cpu-only-analysis.pkl).
//!
//! Each sampled frame's luma is compared with a running-average background.
//! Pixels that differ by more than a threshold mark grid cells active,
//! 8-connected active cells form components, and each component becomes a
//! square region at least the detector's input size, so the crop it yields
//! is never upscaled. Overlapping regions merge, and the closest pairs merge
//! until at most `max_regions` remain. A frame where most of the image
//! changed at once (lights on, IR switch) re-learns the background instead
//! of reporting motion everywhere.

use super::frame::{PixelRect, YuvFrame};

/// Tuning for [`MotionRegionDetector`].
#[derive(Debug, Clone)]
pub struct MotionRegionConfig {
    /// Per-pixel absolute luma difference from the background that counts as
    /// change (the camera's `motion_luma_threshold`).
    pub luma_threshold: u8,
    /// Grid cell side, in analysed pixels.
    pub cell: u32,
    /// Fraction of a cell's pixels that must change for the cell to count.
    pub cell_fraction: f32,
    /// Components smaller than this fraction of the frame are noise.
    pub min_area_fraction: f32,
    /// Share of the background replaced by each frame.
    pub background_alpha: f32,
    /// Fraction of active cells at which the change is treated as global
    /// and the background re-learnt.
    pub global_change_fraction: f32,
    /// Smallest region side in frame pixels: the detector's input size, so
    /// a crop is downscaled or kept, never upscaled.
    pub min_side: u32,
    /// Most regions one frame yields.
    pub max_regions: usize,
}

impl Default for MotionRegionConfig {
    fn default() -> Self {
        Self {
            luma_threshold: 25,
            cell: 16,
            cell_fraction: 0.1,
            min_area_fraction: 0.0005,
            background_alpha: 0.1,
            global_change_fraction: 0.6,
            min_side: 320,
            max_regions: 3,
        }
    }
}

/// Analysis is done on at most this many columns; wider frames are sampled
/// with a stride, so a 1080p keyframe costs about what a substream frame
/// does.
const MAX_ANALYSIS_WIDTH: u32 = 640;

/// Running-background motion detector for one camera.
#[derive(Debug)]
pub struct MotionRegionDetector {
    config: MotionRegionConfig,
    /// Background luma per sampled pixel; empty until the first frame.
    background: Vec<f32>,
    /// Frame dimensions the background was learnt at.
    dims: (u32, u32),
}

impl MotionRegionDetector {
    #[must_use]
    pub fn new(config: MotionRegionConfig) -> Self {
        Self {
            config,
            background: Vec::new(),
            dims: (0, 0),
        }
    }

    /// Regions with motion in `frame`, in frame pixels. The first frame,
    /// and the first after a resolution change, only learns the background.
    pub fn detect(&mut self, frame: &YuvFrame) -> Vec<PixelRect> {
        let (width, height) = (frame.width(), frame.height());
        let stride = width.div_ceil(MAX_ANALYSIS_WIDTH).max(1);
        let (sw, sh) = (width.div_ceil(stride), height.div_ceil(stride));
        let luma = frame.luma();
        let sample = |sx: u32, sy: u32| -> f32 {
            let (x, y) = ((sx * stride).min(width - 1), (sy * stride).min(height - 1));
            f32::from(luma.get((y * width + x) as usize).copied().unwrap_or(0))
        };

        if self.dims != (width, height) || self.background.is_empty() {
            self.relearn(sw, sh, &sample);
            self.dims = (width, height);
            return Vec::new();
        }

        // Cells in sampled coordinates.
        let cell = (self.config.cell / stride).max(1);
        let (cols, rows) = (sw.div_ceil(cell), sh.div_ceil(cell));
        let mut changed = vec![0u32; (cols * rows) as usize];
        let mut totals = vec![0u32; (cols * rows) as usize];
        let threshold = f32::from(self.config.luma_threshold);
        let alpha = self.config.background_alpha;
        for sy in 0..sh {
            for sx in 0..sw {
                let idx = (sy * sw + sx) as usize;
                let value = sample(sx, sy);
                let Some(bg) = self.background.get_mut(idx) else {
                    continue;
                };
                let c = ((sy / cell) * cols + sx / cell) as usize;
                if let Some(total) = totals.get_mut(c) {
                    *total += 1;
                }
                if (value - *bg).abs() > threshold
                    && let Some(n) = changed.get_mut(c)
                {
                    *n += 1;
                }
                *bg += alpha * (value - *bg);
            }
        }
        let active: Vec<bool> = changed
            .iter()
            .zip(&totals)
            .map(|(&n, &t)| t > 0 && n as f32 >= self.config.cell_fraction * t as f32)
            .collect();
        let active_count = active.iter().filter(|a| **a).count();
        if active_count as f32 >= self.config.global_change_fraction * active.len() as f32 {
            self.relearn(sw, sh, &sample);
            return Vec::new();
        }

        let cell_px = cell * stride;
        let min_area = (self.config.min_area_fraction * (width * height) as f32) as u64;
        let boxes: Vec<PixelRect> = components(&active, cols, rows)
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
            .collect();
        merge_regions(
            boxes,
            self.config.min_side,
            self.config.max_regions,
            width,
            height,
        )
    }

    /// Forget the background, e.g. after the stream reconnects.
    pub fn reset(&mut self) {
        self.background.clear();
        self.dims = (0, 0);
    }

    fn relearn(&mut self, sw: u32, sh: u32, sample: &impl Fn(u32, u32) -> f32) {
        self.background.clear();
        self.background.reserve((sw * sh) as usize);
        for sy in 0..sh {
            for sx in 0..sw {
                self.background.push(sample(sx, sy));
            }
        }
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
