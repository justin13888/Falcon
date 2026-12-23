//! Which regions of a frame to infer
//! (adr/0058-detector-regions-from-tracks-and-motion-gated-on.pkl).
//!
//! Regions are chosen from the boxes of tracked objects first and the motion
//! boxes those leave uncovered second. Each region is a square with a margin
//! around what it holds, at least the detector's input size, so the crop it
//! yields is never upscaled. Boxes share a region when that shows the
//! detector no more pixels than their own regions would, and the closest
//! regions merge until at most `max_regions` remain.

use super::MotionRegionConfig;
use crate::analysis::frame::PixelRect;
use crate::detector::BoundingBox;

/// What one frame's regions must look at, in frame pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegionTargets<'a> {
    /// Boxes of tracked objects to look for, always covered.
    pub tracks: &'a [PixelRect],
    /// Motion boxes ([`detect`](super::MotionRegionDetector::detect)), always covered.
    pub motion: &'a [PixelRect],
    /// Boxes of stationary objects due a re-check, in order of urgency.
    /// Each is covered only where that merges no regions; the others wait.
    pub rechecks: &'a [PixelRect],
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

pub(crate) fn overlaps(a: &PixelRect, b: &PixelRect) -> bool {
    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
}

/// The whole pixels a detection's box touches.
pub(crate) fn rect_of(b: &BoundingBox) -> PixelRect {
    // A float cast saturates, so a coordinate left of the frame is 0.
    let (x, y) = (b.xmin.floor() as u32, b.ymin.floor() as u32);
    let (right, bottom) = (b.xmax.ceil() as u32, b.ymax.ceil() as u32);
    PixelRect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))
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
