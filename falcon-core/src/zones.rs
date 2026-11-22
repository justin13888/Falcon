//! Motion-zone polygon rasterization
//! ([stream/recording](../../docs/stream/recording.md) "Per-camera polygon
//! zones").
//!
//! A zone is a polygon in normalized `[0, 1]` frame coordinates (origin
//! top-left), resolution-independent by construction. It is rasterized to a
//! bitmask **once** — at config load for validation, and again when a motion
//! gate is built or the analysis dimensions change — never per frame: the
//! per-keyframe hot path does a bitmask test, and no point-in-polygon test
//! ever runs per pixel per frame.
//!
//! This lives in `falcon-core` (rather than `falcon-vision`, which owns the
//! motion gate) because configuration validation must reject a polygon whose
//! mask is empty at the analysis resolution — a zone that can never fire
//! means a camera that never records — and config loading lives here.

/// Fixed analysis-buffer width the motion gate diffs at
/// ([stream/recording](../../docs/stream/recording.md) `LumaDeltaGate`
/// step 1); zone masks are validated against this resolution at config load.
pub const ZONE_ANALYSIS_WIDTH: u32 = 320;
/// Fixed analysis-buffer height (16:9 companion of [`ZONE_ANALYSIS_WIDTH`]).
pub const ZONE_ANALYSIS_HEIGHT: u32 = 180;

/// A polygon rasterized to a `width` x `height` bitmask (even-odd fill,
/// sampled at pixel centers), with the inside-pixel count precomputed as the
/// changed-fraction denominator.
#[derive(Debug, Clone)]
pub struct ZoneMask {
    width: u32,
    height: u32,
    inside: Vec<bool>,
    inside_count: u32,
}

impl ZoneMask {
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of pixels inside the polygon — the denominator of the zone's
    /// changed fraction.
    #[must_use]
    pub fn inside_count(&self) -> u32 {
        self.inside_count
    }

    /// A mask no pixel center falls inside. At the load-time analysis
    /// resolution this is a configuration error
    /// ([configuration](../../docs/configuration.md) zone rasterization
    /// rule).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inside_count == 0
    }

    /// Whether the pixel at `(x, y)` is inside the polygon. Out-of-bounds
    /// coordinates are outside.
    #[must_use]
    pub fn contains(&self, x: u32, y: u32) -> bool {
        if x >= self.width {
            return false;
        }
        self.inside
            .get((y as usize) * (self.width as usize) + (x as usize))
            .copied()
            .unwrap_or(false)
    }

    /// Row-major inside flags, one per pixel — for callers that walk the
    /// whole buffer in lockstep with an image of the same dimensions.
    #[must_use]
    pub fn as_slice(&self) -> &[bool] {
        &self.inside
    }
}

/// Rasterize `polygon` (normalized `[0, 1]` coordinates, origin top-left) to
/// a `width` x `height` [`ZoneMask`] using even-odd fill sampled at pixel
/// centers ([stream/recording](../../docs/stream/recording.md) "Rasterized
/// once at config load").
///
/// Fewer than 3 vertices rasterizes to an empty mask (a degenerate polygon
/// has no interior); config validation rejects that case before it gets
/// here.
#[must_use]
pub fn rasterize_polygon(polygon: &[[f64; 2]], width: u32, height: u32) -> ZoneMask {
    let mut inside = vec![false; (width as usize) * (height as usize)];
    let mut inside_count = 0u32;
    if polygon.len() >= 3 && width > 0 && height > 0 {
        let mut crossings: Vec<f64> = Vec::with_capacity(polygon.len());
        for y in 0..height {
            let cy = (f64::from(y) + 0.5) / f64::from(height);
            // X coordinates where a polygon edge crosses this row's
            // pixel-center scanline. The half-open `(y1 <= cy) != (y2 <= cy)`
            // test counts an edge exactly once at shared vertices and skips
            // horizontal edges (both endpoints on the same side).
            crossings.clear();
            for (i, &[x1, y1]) in polygon.iter().enumerate() {
                let &[x2, y2] = polygon.get((i + 1) % polygon.len()).unwrap_or(&[0.0, 0.0]);
                if (y1 <= cy) != (y2 <= cy) {
                    crossings.push(x1 + (cy - y1) * (x2 - x1) / (y2 - y1));
                }
            }
            crossings.sort_by(f64::total_cmp);
            // Even-odd: a pixel center with an odd number of crossings to its
            // left is inside. Centers are strictly increasing across the row,
            // so one pointer walk covers all pixels.
            let mut crossed = 0usize;
            for x in 0..width {
                let cx = (f64::from(x) + 0.5) / f64::from(width);
                while crossings.get(crossed).is_some_and(|&cross| cross < cx) {
                    crossed += 1;
                }
                if crossed % 2 == 1
                    && let Some(cell) =
                        inside.get_mut((y as usize) * (width as usize) + (x as usize))
                {
                    *cell = true;
                    inside_count += 1;
                }
            }
        }
    }
    ZoneMask {
        width,
        height,
        inside,
        inside_count,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const FULL: [[f64; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    #[test]
    fn full_frame_polygon_covers_every_pixel() {
        let mask = rasterize_polygon(&FULL, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT);
        assert_eq!(
            mask.inside_count(),
            ZONE_ANALYSIS_WIDTH * ZONE_ANALYSIS_HEIGHT
        );
        assert!(mask.contains(0, 0));
        assert!(mask.contains(ZONE_ANALYSIS_WIDTH - 1, ZONE_ANALYSIS_HEIGHT - 1));
        assert!(!mask.contains(ZONE_ANALYSIS_WIDTH, 0), "out of bounds");
    }

    #[test]
    fn left_half_rectangle_covers_exactly_half() {
        let left = [[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]];
        let mask = rasterize_polygon(&left, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT);
        // Pixel centers at (x + 0.5)/320: x = 0..159 lie strictly left of 0.5.
        assert_eq!(
            mask.inside_count(),
            (ZONE_ANALYSIS_WIDTH / 2) * ZONE_ANALYSIS_HEIGHT
        );
        assert!(mask.contains(159, 90));
        assert!(!mask.contains(160, 90));
    }

    #[test]
    fn triangle_covers_roughly_half_its_bounding_box() {
        let tri = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let mask = rasterize_polygon(&tri, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT);
        let total = f64::from(ZONE_ANALYSIS_WIDTH * ZONE_ANALYSIS_HEIGHT);
        let frac = f64::from(mask.inside_count()) / total;
        assert!((frac - 0.5).abs() < 0.01, "triangle fraction {frac}");
        assert!(mask.contains(10, 10), "near the right-angle corner");
        assert!(!mask.contains(ZONE_ANALYSIS_WIDTH - 1, ZONE_ANALYSIS_HEIGHT - 1));
    }

    /// Even-odd fill: a square ring (outer square plus an inner square
    /// traced in the same winding) leaves the doubly-crossed hole empty.
    #[test]
    fn even_odd_fill_leaves_holes_empty() {
        // Outer square then inner square traced in the same winding: the
        // inner region is crossed twice per scanline side, so even-odd
        // leaves it empty.
        let ring = [
            [0.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0],
            [0.0, 1.0],
            [0.0, 0.0],
            [0.25, 0.25],
            [0.75, 0.25],
            [0.75, 0.75],
            [0.25, 0.75],
            [0.25, 0.25],
        ];
        let mask = rasterize_polygon(&ring, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT);
        assert!(mask.contains(10, 10), "outer band filled");
        assert!(
            !mask.contains(ZONE_ANALYSIS_WIDTH / 2, ZONE_ANALYSIS_HEIGHT / 2),
            "hole left empty by even-odd fill"
        );
    }

    /// A sub-pixel polygon contains no pixel center: the empty mask config
    /// validation must reject ([configuration] zone rasterization rule).
    #[test]
    fn sub_pixel_polygon_rasterizes_empty() {
        let sliver = [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]];
        let mask = rasterize_polygon(&sliver, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT);
        assert!(mask.is_empty());
        assert_eq!(mask.inside_count(), 0);
    }

    #[test]
    fn degenerate_polygons_rasterize_empty() {
        assert!(rasterize_polygon(&[], ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT).is_empty());
        let line = [[0.0, 0.0], [1.0, 1.0]];
        assert!(rasterize_polygon(&line, ZONE_ANALYSIS_WIDTH, ZONE_ANALYSIS_HEIGHT).is_empty());
    }

    /// The same normalized polygon covers the same *fraction* at other
    /// resolutions — masks are rebuilt per analysis dimensions when a source
    /// is smaller than the standard buffer.
    #[test]
    fn rasterization_is_resolution_independent_in_fraction() {
        let left = [[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]];
        let small = rasterize_polygon(&left, 160, 90);
        assert_eq!(small.inside_count(), 80 * 90);
        assert!(small.contains(79, 45));
        assert!(!small.contains(80, 45));
    }
}
