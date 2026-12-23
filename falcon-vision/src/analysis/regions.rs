//! Where in a frame inference should look (adr/0011-cpu-only-analysis.pkl,
//! adr/0058-detector-regions-from-tracks-and-motion-gated-on.pkl).
//!
//! Each sampled frame's luma is compared with a running-average background.
//! Pixels that differ by more than a threshold mark grid cells active,
//! 8-connected active cells form components, and each component's bounding
//! box is one motion box. A frame where most of the image changed at once
//! (lights on, IR switch) re-learns the background instead of reporting
//! motion everywhere.
//!
//! The regions inferred are then chosen from the boxes of tracked objects
//! first and the motion boxes those leave uncovered second. Each region is a
//! square with a margin around what it holds, at least the detector's input
//! size, so the crop it yields is never upscaled. Boxes share a region when
//! that shows the detector no more pixels than their own regions would, and
//! the closest regions merge until at most `max_regions` remain.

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
    /// A region's side over the longest side of what it holds: the margin
    /// that gives the detector context around an object.
    pub region_scale: f32,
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
            region_scale: 1.35,
            max_regions: 3,
        }
    }
}

/// Analysis is done on at most this many columns; wider frames are sampled
/// with a stride, so a 1080p keyframe costs about what a substream frame
/// does.
const MAX_ANALYSIS_WIDTH: u32 = 640;

/// What one frame's regions must look at, in frame pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegionTargets<'a> {
    /// Boxes of tracked objects to look for, always covered.
    pub tracks: &'a [PixelRect],
    /// Motion boxes ([`MotionRegionDetector::detect`]), always covered.
    pub motion: &'a [PixelRect],
    /// Boxes of stationary objects due a re-check, in order of urgency.
    /// Each is covered only where that merges no regions; the others wait.
    pub rechecks: &'a [PixelRect],
}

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

    /// The boxes holding motion in `frame`, in frame pixels; [`Self::regions`]
    /// turns them into regions to infer. The first frame, and the first
    /// after a resolution change, only learns the background.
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
        components(&active, cols, rows)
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

    /// The regions to infer for `targets` in a `width` x `height` frame: at
    /// most `max_regions`, each inside the frame.
    #[must_use]
    pub fn regions(&self, targets: &RegionTargets<'_>, width: u32, height: u32) -> Vec<PixelRect> {
        select_regions(&self.config, targets, width, height)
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

/// The square of side `side` centred on `rect`, shifted to lie inside the
/// frame; an axis of the frame shorter than the side bounds it.
fn square_around(rect: PixelRect, side: u32, width: u32, height: u32) -> PixelRect {
    let (w, h) = (side.min(width), side.min(height));
    let cx = rect.x + rect.width / 2;
    let cy = rect.y + rect.height / 2;
    let x = cx.saturating_sub(w / 2).min(width - w);
    let y = cy.saturating_sub(h / 2).min(height - h);
    PixelRect::new(x, y, w, h)
}

/// Boxes that share one region.
#[derive(Debug, Clone, Copy)]
struct Cluster {
    /// The union of the boxes.
    hull: PixelRect,
    /// The region's side before the frame bounds it.
    side: u32,
    /// The region; it always contains `hull`.
    region: PixelRect,
}

/// Builds the clusters of one frame.
struct Selector<'a> {
    config: &'a MotionRegionConfig,
    width: u32,
    height: u32,
    clusters: Vec<Cluster>,
}

impl Selector<'_> {
    fn cluster(&self, hull: PixelRect) -> Cluster {
        let longest = hull.width.max(hull.height);
        let side = ((longest as f32 * self.config.region_scale).round() as u32)
            .max(longest)
            .max(self.config.min_side);
        Cluster {
            hull,
            side,
            region: square_around(hull, side, self.width, self.height),
        }
    }

    /// `a` and `b` in one region, when one's region already holds the other,
    /// or a region around both shows the detector no more pixels than the
    /// two apart would.
    fn worth_joining(&self, a: &Cluster, b: &Cluster) -> Option<Cluster> {
        for (outer, inner) in [(a, b), (b, a)] {
            if outer.region.contains(&inner.hull) {
                let hull = outer.hull.union(&inner.hull);
                return Some(Cluster { hull, ..*outer });
            }
        }
        let area = |c: &Cluster| u64::from(c.side).pow(2);
        let joined = self.cluster(a.hull.union(&b.hull));
        (area(&joined) <= area(a) + area(b)).then_some(joined)
    }

    /// Cover `target`: by a region that already does, by one worth widening,
    /// or by its own when fewer than `room` exist. Returns whether it is
    /// covered.
    fn cover(&mut self, target: PixelRect, room: usize) -> bool {
        let target = target.clamp_to(self.width, self.height);
        if target.is_empty() {
            return true;
        }
        if let Some(c) = self
            .clusters
            .iter_mut()
            .find(|c| c.region.contains(&target))
        {
            c.hull = c.hull.union(&target);
            return true;
        }
        let own = self.cluster(target);
        let widened = self
            .clusters
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((i, self.worth_joining(c, &own)?)))
            .min_by_key(|(_, joined)| joined.side);
        if let Some((i, joined)) = widened {
            if let Some(slot) = self.clusters.get_mut(i) {
                *slot = joined;
            }
            return true;
        }
        let fits = self.clusters.len() < room;
        if fits {
            self.clusters.push(own);
        }
        fits
    }

    /// Merge the pairs worth joining, then the pair whose shared region is
    /// smallest while more than `max` regions remain.
    fn settle(&mut self, max: usize) {
        loop {
            let over = self.clusters.len() > max;
            let pair = |i: usize, a: &Cluster, j: usize, b: &Cluster| {
                if let Some(joined) = self.worth_joining(a, b) {
                    return Some((false, joined.side, i, j, joined));
                }
                over.then(|| self.cluster(a.hull.union(&b.hull)))
                    .map(|joined| (true, joined.side, i, j, joined))
            };
            let best = self
                .clusters
                .iter()
                .enumerate()
                .flat_map(|(i, a)| {
                    let rest = self.clusters.iter().enumerate().skip(i + 1);
                    rest.filter_map(move |(j, b)| pair(i, a, j, b))
                })
                .min_by_key(|(forced, side, ..)| (*forced, *side));
            let Some((_, _, i, j, joined)) = best else {
                return;
            };
            self.clusters.remove(j);
            if let Some(slot) = self.clusters.get_mut(i) {
                *slot = joined;
            }
        }
    }
}

/// The regions covering `targets`: tracks first, then the motion they leave
/// uncovered, then the re-checks there is still room for.
///
/// Every region is a square inside the frame with a side of `region_scale`
/// times the longest side of what it holds and at least `min_side`. Where
/// that side exceeds an axis of the frame, the region spans that whole axis.
pub(crate) fn select_regions(
    config: &MotionRegionConfig,
    targets: &RegionTargets<'_>,
    width: u32,
    height: u32,
) -> Vec<PixelRect> {
    let max = config.max_regions.max(1);
    let mut selector = Selector {
        config,
        width,
        height,
        clusters: Vec::new(),
    };
    for target in targets.tracks.iter().chain(targets.motion) {
        selector.cover(*target, usize::MAX);
    }
    selector.settle(max);
    for target in targets.rechecks {
        selector.cover(*target, max);
    }
    let mut regions: Vec<PixelRect> = selector.clusters.iter().map(|c| c.region).collect();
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
