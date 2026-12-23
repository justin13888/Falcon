//! The learnt background a camera's frames are compared with, and the
//! contrast window that decides which differences count (adr/0058).
//!
//! Frames are box-averaged down before anything else, which averages most
//! sensor noise away. A pixel within the noise limit of the background
//! drifts the background toward it, slowly; a pixel outside it leaves the
//! background alone, so a passing object leaves no ghost behind, until it
//! has been outside for the static time and becomes background itself.

use std::time::Duration;

use super::super::frame::YuvFrame;

/// Percentiles of a frame's luma taken as its low and high levels: extreme
/// enough to span the scene, not so extreme that a lamp or a few dead
/// pixels set them.
const LOW_PERCENTILE: f32 = 0.04;
const HIGH_PERCENTILE: f32 = 0.96;
/// Change needed in a scene spanning the full luma range, in multiples of
/// the threshold. Scaled down with the span, never below one.
const FULL_CONTRAST_FACTOR: f32 = 2.0;
/// Share of the background each calibration frame replaces.
const CALIBRATION_ALPHA: f32 = 0.5;

/// A frame's luma, box-averaged by an integer factor.
#[derive(Debug, Clone)]
pub(super) struct Plane {
    pub(super) width: u32,
    pub(super) height: u32,
    /// Frame pixels one side of an analysed pixel covers.
    pub(super) step: u32,
    pixels: Vec<f32>,
}

impl Plane {
    /// `frame` at the integer reduction that brings it closest to
    /// `target_height` rows, never enlarged.
    pub(super) fn of(frame: &YuvFrame, target_height: u32) -> Self {
        let target = target_height.max(1);
        let step = ((frame.height() + target / 2) / target).max(1);
        Self {
            width: frame.width().div_ceil(step),
            height: frame.height().div_ceil(step),
            step,
            pixels: box_average(frame.luma(), frame.width(), step, |v| f32::from(*v)),
        }
    }
}

/// Means of the `step` x `step` blocks of a row-major plane `width` wide.
/// Blocks on the right and bottom edges average the pixels they have.
fn box_average<T>(plane: &[T], width: u32, step: u32, value: impl Fn(&T) -> f32) -> Vec<f32> {
    let (width, step) = (width.max(1) as usize, step.max(1) as usize);
    let mut out = Vec::with_capacity(plane.len() / (step * step) + 1);
    let mut sums = vec![(0.0f32, 0.0f32); width.div_ceil(step)];
    for band in plane.chunks(width * step) {
        sums.fill((0.0, 0.0));
        for row in band.chunks(width) {
            for ((sum, count), block) in sums.iter_mut().zip(row.chunks(step)) {
                *sum += block.iter().map(&value).sum::<f32>();
                *count += block.len() as f32;
            }
        }
        out.extend(sums.iter().map(|(sum, count)| sum / count.max(1.0)));
    }
    out
}

/// The low and high luma levels of a scene.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Levels {
    low: f32,
    high: f32,
}

impl Levels {
    /// The levels of `pixels`; the full range when there are none.
    fn of(pixels: impl Iterator<Item = f32>) -> Self {
        let mut histogram = [0u32; 256];
        let mut total = 0u32;
        for value in pixels {
            // The cast saturates, so any float lands in a bin.
            if let Some(bin) = histogram.get_mut(usize::from(value as u8)) {
                *bin += 1;
                total += 1;
            }
        }
        let level = |percentile: f32| {
            let rank = percentile * total as f32;
            let mut seen = 0u32;
            histogram
                .iter()
                .position(|n| {
                    seen += n;
                    seen as f32 >= rank
                })
                .unwrap_or(255) as f32
        };
        if total == 0 {
            return Self {
                low: 0.0,
                high: 255.0,
            };
        }
        Self {
            low: level(LOW_PERCENTILE),
            high: level(HIGH_PERCENTILE),
        }
    }

    fn blend(&mut self, toward: Self, alpha: f32) {
        self.low += alpha * (toward.low - self.low);
        self.high += alpha * (toward.high - self.high);
    }
}

/// Which luma differences count as change.
///
/// Contrast normalisation clips luma to the scene's levels, stretches them
/// to the full range, and asks for [`FULL_CONTRAST_FACTOR`] times the
/// threshold there. The stretch scales both sides of that comparison, so it
/// is applied to the limit once instead of to every pixel twice. The limit
/// never falls below the threshold itself: stretching a dark, flat scene
/// would otherwise amplify its noise into motion.
#[derive(Debug, Clone, Copy)]
struct ContrastWindow {
    limit: f32,
    low: f32,
    high: f32,
}

impl ContrastWindow {
    fn plain(threshold: f32) -> Self {
        Self {
            limit: threshold,
            low: 0.0,
            high: 255.0,
        }
    }

    /// The clip leaves twice the limit of headroom beyond each level, so an
    /// object brighter than the whole scene still counts in front of a
    /// surface that is itself the brightest thing in it.
    fn normalised(threshold: f32, levels: Levels) -> Self {
        let span = (levels.high - levels.low) / 255.0;
        let limit = threshold * (FULL_CONTRAST_FACTOR * span).max(1.0);
        Self {
            limit,
            low: levels.low - 2.0 * limit,
            high: levels.high + 2.0 * limit,
        }
    }

    fn changed(&self, background: f32, value: f32) -> bool {
        let clip = |v: f32| v.clamp(self.low, self.high);
        (clip(value) - clip(background)).abs() > self.limit
    }
}

/// The learnt background of one camera at one frame size.
#[derive(Debug)]
pub(super) struct Background {
    frame_size: (u32, u32),
    luma: Vec<f32>,
    /// When each pixel began to differ from the background, if it does.
    changed_since: Vec<Option<Duration>>,
    /// Pixels not wholly under a mask. Masked ones are constant black, so
    /// they count toward neither the levels nor the lightswitch share.
    visible: Vec<bool>,
    levels: Levels,
}

impl Background {
    /// Start over from one frame. `masked` flags the frame pixels analysis
    /// never sees.
    pub(super) fn seed(frame: &YuvFrame, plane: &Plane, masked: Option<&[bool]>) -> Self {
        let visible = match masked {
            Some(masked) if masked.len() == frame.luma().len() => {
                box_average(masked, frame.width(), plane.step, |m| {
                    f32::from(u8::from(*m))
                })
                .into_iter()
                .map(|share| share < 1.0)
                .collect()
            }
            _ => vec![true; plane.pixels.len()],
        };
        let levels = visible_levels(plane, &visible);
        Self {
            frame_size: (frame.width(), frame.height()),
            luma: plane.pixels.clone(),
            changed_since: vec![None; plane.pixels.len()],
            visible,
            levels,
        }
    }

    /// Whether this background was learnt at `frame`'s size.
    pub(super) fn fits(&self, frame: &YuvFrame) -> bool {
        self.frame_size == (frame.width(), frame.height())
    }

    pub(super) fn visible(&self) -> &[bool] {
        &self.visible
    }

    /// Which pixels of `plane` differ from the background.
    pub(super) fn compare(&self, plane: &Plane, threshold: u8, normalise: bool) -> Vec<bool> {
        let threshold = f32::from(threshold);
        let window = if normalise {
            ContrastWindow::normalised(threshold, self.levels)
        } else {
            ContrastWindow::plain(threshold)
        };
        self.luma
            .iter()
            .zip(&plane.pixels)
            .map(|(background, value)| window.changed(*background, *value))
            .collect()
    }

    /// Learn `plane` fast, whatever changed in it.
    pub(super) fn calibrate(&mut self, plane: &Plane) {
        for (background, value) in self.luma.iter_mut().zip(&plane.pixels) {
            *background += CALIBRATION_ALPHA * (value - *background);
        }
        self.levels
            .blend(visible_levels(plane, &self.visible), CALIBRATION_ALPHA);
    }

    /// Follow `plane`, seen at `now`, `elapsed` after the frame before it:
    /// unchanged pixels drift the background with time constant `drift`,
    /// and pixels `changed` for `static_time` without a break replace it.
    pub(super) fn follow(
        &mut self,
        plane: &Plane,
        changed: &[bool],
        now: Duration,
        elapsed: Duration,
        drift: Duration,
        static_time: Duration,
    ) {
        let drift = drift.as_secs_f32().max(f32::EPSILON);
        let alpha = 1.0 - (-elapsed.as_secs_f32() / drift).exp();
        let pixels = self.luma.iter_mut().zip(&mut self.changed_since);
        for ((background, since), (value, changed)) in pixels.zip(plane.pixels.iter().zip(changed))
        {
            if !changed {
                *since = None;
                *background += alpha * (value - *background);
            } else if now.saturating_sub(*since.get_or_insert(now)) >= static_time {
                *since = None;
                *background = *value;
            }
        }
        self.levels
            .blend(visible_levels(plane, &self.visible), alpha);
    }
}

fn visible_levels(plane: &Plane, visible: &[bool]) -> Levels {
    Levels::of(
        plane
            .pixels
            .iter()
            .zip(visible)
            .filter(|(_, visible)| **visible)
            .map(|(value, _)| *value),
    )
}

#[cfg(test)]
mod tests;
