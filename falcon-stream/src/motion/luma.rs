//! Luma analysis primitives for [`super::LumaDeltaGate`]
//! ([stream/recording](../../../docs/stream/recording.md) `LumaDeltaGate`):
//! box-filter downscale to the fixed analysis resolution, per-pixel delta
//! counting, and windowed SSIM over the changed windows.

use image::DynamicImage;

/// SSIM stabilization constants for 8-bit dynamic range:
/// `C1 = (0.01 * 255)^2`, `C2 = (0.03 * 255)^2` (Wang et al. 2004).
const SSIM_C1: f64 = 6.5025;
const SSIM_C2: f64 = 58.5225;

/// SSIM window side ([stream/recording] `LumaDeltaGate` step 5).
const SSIM_WINDOW: u32 = 8;

/// An 8-bit luma image at (or letterbox-fit inside) the fixed analysis
/// resolution. Non-16:9 sources are scaled to fit, so the buffer holds only
/// in-frame pixels — letterboxed padding never exists to be miscounted.
#[derive(Debug, Clone)]
pub(super) struct LumaFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Outcome of a per-pixel delta pass.
#[derive(Debug, Clone, Copy)]
pub(super) struct DeltaCount {
    pub(super) changed: u32,
    pub(super) total: u32,
}

impl DeltaCount {
    pub(super) fn changed_fraction(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        self.changed as f32 / self.total as f32
    }
}

impl LumaFrame {
    /// Convert to 8-bit luma and box-filter down to fit `max_w` x `max_h`,
    /// preserving aspect ratio ([stream/recording] `LumaDeltaGate` step 1).
    pub(super) fn from_image(image: &DynamicImage, max_w: u32, max_h: u32) -> Self {
        let luma = image.to_luma8();
        let (src_w, src_h) = luma.dimensions();
        if src_w == 0 || src_h == 0 {
            return Self {
                width: 0,
                height: 0,
                pixels: Vec::new(),
            };
        }
        // Downscale only: a source already smaller than the analysis buffer
        // is analyzed at its native resolution (upscaling would fabricate
        // pixels without adding information; thresholds are fractional, so
        // the smaller denominator is fine).
        let scale = f64::min(
            f64::from(max_w) / f64::from(src_w),
            f64::from(max_h) / f64::from(src_h),
        )
        .min(1.0);
        let width = ((f64::from(src_w) * scale).round() as u32).clamp(1, max_w);
        let height = ((f64::from(src_h) * scale).round() as u32).clamp(1, max_h);
        let src = luma.as_raw();
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for oy in 0..height {
            // Source row span for this output row (box filter: average the
            // whole covered rectangle; spans are non-empty by construction).
            let sy0 = (u64::from(oy) * u64::from(src_h) / u64::from(height)) as u32;
            let sy1 = ((u64::from(oy + 1) * u64::from(src_h)).div_ceil(u64::from(height)) as u32)
                .clamp(sy0 + 1, src_h);
            for ox in 0..width {
                let sx0 = (u64::from(ox) * u64::from(src_w) / u64::from(width)) as u32;
                let sx1 = ((u64::from(ox + 1) * u64::from(src_w)).div_ceil(u64::from(width))
                    as u32)
                    .clamp(sx0 + 1, src_w);
                let mut sum: u64 = 0;
                for sy in sy0..sy1 {
                    let row_start = (sy * src_w + sx0) as usize;
                    let row_end = (sy * src_w + sx1) as usize;
                    sum += src
                        .get(row_start..row_end)
                        .map_or(0u64, |row| row.iter().map(|&p| u64::from(p)).sum());
                }
                let count = u64::from(sy1 - sy0) * u64::from(sx1 - sx0);
                pixels.push((sum / count.max(1)) as u8);
            }
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    pub(super) fn same_dimensions(&self, other: &Self) -> bool {
        self.width == other.width && self.height == other.height && self.width > 0
    }

    /// `(width, height)` of the analysis buffer — what zone masks must be
    /// rasterized at to align with it.
    pub(super) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn pixel(&self, x: u32, y: u32) -> u8 {
        self.pixels
            .get((y * self.width + x) as usize)
            .copied()
            .unwrap_or(0)
    }
}

/// Count pixels whose absolute luma difference is `>= threshold`
/// ([stream/recording] `LumaDeltaGate` step 2). Callers guarantee equal
/// dimensions (`same_dimensions`).
pub(super) fn pixel_delta(baseline: &LumaFrame, current: &LumaFrame, threshold: u8) -> DeltaCount {
    let changed = baseline
        .pixels
        .iter()
        .zip(current.pixels.iter())
        .filter(|&(&a, &b)| a.abs_diff(b) >= threshold)
        .count() as u32;
    DeltaCount {
        changed,
        total: baseline.pixels.len() as u32,
    }
}

/// Row-major changed-pixel flags: `true` where the absolute luma difference
/// is `>= threshold`. One delta pass shared by every zone's count
/// ([stream/recording] "Per-camera polygon zones" — the hot path does a
/// bitmask test and an integer increment per zone, not a re-diff).
pub(super) fn changed_map(baseline: &LumaFrame, current: &LumaFrame, threshold: u8) -> Vec<bool> {
    baseline
        .pixels
        .iter()
        .zip(current.pixels.iter())
        .map(|(&a, &b)| a.abs_diff(b) >= threshold)
        .collect()
}

/// Mean SSIM over the full 8x8 windows that contain at least one changed
/// pixel ([stream/recording] `LumaDeltaGate` step 5). Returns `None` when no
/// window qualifies (then there is nothing structural to confirm).
pub(super) fn mean_ssim_changed_windows(
    baseline: &LumaFrame,
    current: &LumaFrame,
    threshold: u8,
) -> Option<f64> {
    mean_ssim_windows_matching(baseline, current, |x, y| {
        baseline.pixel(x, y).abs_diff(current.pixel(x, y)) >= threshold
    })
}

/// Mean SSIM over the full 8x8 windows containing at least one pixel that
/// satisfies `qualifies` — the zoned generalization of
/// [`mean_ssim_changed_windows`] ([stream/recording] step 5: "the 8x8
/// windows, restricted to the firing zones, that contain at least one
/// changed pixel"). Returns `None` when no window qualifies.
pub(super) fn mean_ssim_windows_matching(
    baseline: &LumaFrame,
    current: &LumaFrame,
    qualifies: impl Fn(u32, u32) -> bool,
) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut count = 0u32;
    let mut wy = 0;
    while wy + SSIM_WINDOW <= baseline.height {
        let mut wx = 0;
        while wx + SSIM_WINDOW <= baseline.width {
            if window_matches(wx, wy, &qualifies) {
                sum += window_ssim(baseline, current, wx, wy);
                count += 1;
            }
            wx += SSIM_WINDOW;
        }
        wy += SSIM_WINDOW;
    }
    (count > 0).then(|| sum / f64::from(count))
}

fn window_matches(wx: u32, wy: u32, qualifies: &impl Fn(u32, u32) -> bool) -> bool {
    for y in wy..wy + SSIM_WINDOW {
        for x in wx..wx + SSIM_WINDOW {
            if qualifies(x, y) {
                return true;
            }
        }
    }
    false
}

/// Standard single-window SSIM (Wang et al. 2004):
/// `((2 mu_x mu_y + C1)(2 sigma_xy + C2)) / ((mu_x^2 + mu_y^2 + C1)(sigma_x^2 + sigma_y^2 + C2))`.
fn window_ssim(a: &LumaFrame, b: &LumaFrame, wx: u32, wy: u32) -> f64 {
    let n = f64::from(SSIM_WINDOW * SSIM_WINDOW);
    let mut sum_a = 0.0f64;
    let mut sum_b = 0.0f64;
    for y in wy..wy + SSIM_WINDOW {
        for x in wx..wx + SSIM_WINDOW {
            sum_a += f64::from(a.pixel(x, y));
            sum_b += f64::from(b.pixel(x, y));
        }
    }
    let mu_a = sum_a / n;
    let mu_b = sum_b / n;
    let mut var_a = 0.0f64;
    let mut var_b = 0.0f64;
    let mut cov = 0.0f64;
    for y in wy..wy + SSIM_WINDOW {
        for x in wx..wx + SSIM_WINDOW {
            let da = f64::from(a.pixel(x, y)) - mu_a;
            let db = f64::from(b.pixel(x, y)) - mu_b;
            var_a += da * da;
            var_b += db * db;
            cov += da * db;
        }
    }
    var_a /= n;
    var_b /= n;
    cov /= n;
    ((2.0 * mu_a * mu_b + SSIM_C1) * (2.0 * cov + SSIM_C2))
        / ((mu_a * mu_a + mu_b * mu_b + SSIM_C1) * (var_a + var_b + SSIM_C2))
}
