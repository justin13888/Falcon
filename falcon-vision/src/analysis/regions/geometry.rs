//! Region geometry: cell components, the squares around them and how they
//! merge, and the tiles that cover a whole frame.

use super::super::frame::PixelRect;

/// Bounding cell boxes `(col0, row0, col1, row1)` of the 8-connected
/// components of `active`.
pub(super) fn components(active: &[bool], cols: u32, rows: u32) -> Vec<(u32, u32, u32, u32)> {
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
pub(super) fn merge_regions(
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
