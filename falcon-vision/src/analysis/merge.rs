//! One detection per object across a frame's regions.
//!
//! A frame's regions may overlap (whole-frame tiles shift inward at the
//! right and bottom edges, adr/0035; squared motion regions can too) and
//! always meet at seams. An object in an overlap comes back once per region
//! that holds it, and an object across a seam comes back as one cut-off
//! piece per side. The detector's own NMS only ran inside each crop, so
//! these are folded here, in frame coordinates, before the tracker sees
//! them: otherwise each copy opens its own track, runs the face stack, and
//! writes its own rows.
//!
//! Two same-label detections from different regions are one object when
//! one lies mostly inside the other, or when both are cut off by their own
//! region's edge and abut along that cut. Detections from the same region
//! are never folded: the detector already decided those are distinct.
//!
//! A detection still cut off after folding shows part of an object, which a
//! detector can score as high as a whole one, so its confidence is capped
//! (adr/0058). The frame's own edge cuts nothing off.

use super::frame::PixelRect;
use crate::detector::{BoundingBox, Detection};

/// Intersection over the smaller box at which two copies are one object.
/// A copy cut short by its crop still lies wholly inside the full one.
const CONTAINED: f32 = 0.6;

/// How far, in pixels, a box edge may sit from its crop edge and still
/// count as cut off by it, and how far apart two pieces may sit across a
/// seam and still abut. Detector boxes are sub-pixel regressions.
const SEAM_SLACK: f32 = 2.0;

/// Share of the shorter piece's extent along a seam that the two pieces
/// must share for them to be one object cut in two.
const SEAM_OVERLAP: f32 = 0.5;

/// Most confidence a detection cut off by a region's edge keeps: enough to
/// follow an object, short of a detection that saw all of it.
const CUT_CONFIDENCE: f32 = 0.6;

/// Fold `found`, each detection paired with the region of a `frame` (width,
/// height) it was inferred in, into one detection per object: a group's box
/// is the union of its members and its confidence their highest, capped at
/// [`CUT_CONFIDENCE`] when no member shows where the object ends.
pub(crate) fn merge_across_regions(
    mut found: Vec<(Detection, PixelRect)>,
    frame: (u32, u32),
) -> Vec<Detection> {
    found.sort_by(|a, b| b.0.confidence.total_cmp(&a.0.confidence));
    let mut groups: Vec<Group> = Vec::with_capacity(found.len());
    for (detection, region) in found {
        let joined = groups
            .iter_mut()
            .find(|g| g.admits(&detection, region))
            .map(|g| g.join(&detection, region))
            .is_some();
        if !joined {
            groups.push(Group {
                members: vec![(detection.bbox, region)],
                merged: detection,
            });
        }
    }
    groups.into_iter().map(|g| g.finish(frame)).collect()
}

struct Group {
    /// Each member's own box and region.
    members: Vec<(BoundingBox, PixelRect)>,
    merged: Detection,
}

impl Group {
    fn admits(&self, detection: &Detection, region: PixelRect) -> bool {
        detection.label == self.merged.label
            && self.members.iter().all(|(_, r)| *r != region)
            && self
                .members
                .iter()
                .any(|(b, r)| same_object(b, *r, &detection.bbox, region))
    }

    fn join(&mut self, detection: &Detection, region: PixelRect) {
        let m = &mut self.merged.bbox;
        let d = &detection.bbox;
        *m = BoundingBox {
            xmin: m.xmin.min(d.xmin),
            ymin: m.ymin.min(d.ymin),
            xmax: m.xmax.max(d.xmax),
            ymax: m.ymax.max(d.ymax),
        };
        self.merged.confidence = self.merged.confidence.max(detection.confidence);
        self.members.push((detection.bbox, region));
    }

    fn finish(self, frame: (u32, u32)) -> Detection {
        let cut = self.is_cut(frame);
        let mut merged = self.merged;
        if cut {
            merged.confidence = merged.confidence.min(CUT_CONFIDENCE);
        }
        merged
    }

    /// Whether the merged box ends, on some side, only where regions do.
    fn is_cut(&self, (width, height): (u32, u32)) -> bool {
        let m = &self.merged.bbox;
        let near = |x: f32, edge: u32| (x - edge as f32).abs() <= SEAM_SLACK;
        // Per member and side: whether it reaches the merged box's side, and
        // whether its region cut it off there.
        let sides = |(b, r): &(BoundingBox, PixelRect)| {
            [
                (b.xmin - m.xmin, r.x > 0 && near(b.xmin, r.x)),
                (b.ymin - m.ymin, r.y > 0 && near(b.ymin, r.y)),
                (
                    m.xmax - b.xmax,
                    r.right() < width && near(b.xmax, r.right()),
                ),
                (
                    m.ymax - b.ymax,
                    r.bottom() < height && near(b.ymax, r.bottom()),
                ),
            ]
        };
        let mut ends = [false; 4];
        for member in &self.members {
            for (end, (short, cut)) in ends.iter_mut().zip(sides(member)) {
                *end |= short <= SEAM_SLACK && !cut;
            }
        }
        ends.contains(&false)
    }
}

/// Whether `a`, found in `ra`, and `b`, found in `rb`, are one object.
fn same_object(a: &BoundingBox, ra: PixelRect, b: &BoundingBox, rb: PixelRect) -> bool {
    let smaller = a.area().min(b.area());
    if smaller > 0.0 && intersection(a, b) / smaller >= CONTAINED {
        return true;
    }
    cut_across_seam(a, ra, b, rb) || cut_across_seam(b, rb, a, ra)
}

/// `a` is cut off by its region's right (or bottom) edge, `b` by its
/// region's left (or top) edge, and they meet there.
fn cut_across_seam(a: &BoundingBox, ra: PixelRect, b: &BoundingBox, rb: PixelRect) -> bool {
    let near = |x: f32, edge: u32| (x - edge as f32).abs() <= SEAM_SLACK;
    let horizontal = near(a.xmax, ra.right())
        && near(b.xmin, rb.x)
        && (a.xmax - b.xmin).abs() <= SEAM_SLACK
        && shared(a.ymin, a.ymax, b.ymin, b.ymax);
    let vertical = near(a.ymax, ra.bottom())
        && near(b.ymin, rb.y)
        && (a.ymax - b.ymin).abs() <= SEAM_SLACK
        && shared(a.xmin, a.xmax, b.xmin, b.xmax);
    horizontal || vertical
}

/// Whether two spans share at least [`SEAM_OVERLAP`] of the shorter one.
fn shared(a0: f32, a1: f32, b0: f32, b1: f32) -> bool {
    let shorter = (a1 - a0).min(b1 - b0);
    shorter > 0.0 && (a1.min(b1) - a0.max(b0)) / shorter >= SEAM_OVERLAP
}

fn intersection(a: &BoundingBox, b: &BoundingBox) -> f32 {
    let w = (a.xmax.min(b.xmax) - a.xmin.max(b.xmin)).max(0.0);
    let h = (a.ymax.min(b.ymax) - a.ymin.max(b.ymin)).max(0.0);
    w * h
}

#[cfg(test)]
mod tests;
