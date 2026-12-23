//! A decoded analysis frame and the pixel rectangles cut from it.
//!
//! Frames stay in the decoder's I420 layout: motion analysis reads only the
//! Y plane, and inference converts only the regions it runs on to RGB, so a
//! frame with no motion is never converted at all (adr/0011).

use std::sync::Arc;
use std::time::Duration;

use image::RgbImage;

use crate::error::CvError;

/// An axis-aligned rectangle in frame pixels, origin top-left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    #[must_use]
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// One past the rightmost column.
    #[must_use]
    pub fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// One past the bottom row.
    #[must_use]
    pub fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    #[must_use]
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// The smallest rectangle holding both.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }

    /// Whether `other` lies wholly inside `self`.
    #[must_use]
    pub fn contains(&self, other: &Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    /// This rectangle cut down to a `width` x `height` frame. Empty when it
    /// lies wholly outside.
    #[must_use]
    pub fn clamp_to(&self, width: u32, height: u32) -> Self {
        let x = self.x.min(width);
        let y = self.y.min(height);
        Self::new(
            x,
            y,
            self.right().min(width) - x,
            self.bottom().min(height) - y,
        )
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// One decoded frame in tightly packed I420: a full-resolution Y plane and
/// two half-resolution chroma planes. Cloning is cheap; the planes are
/// shared.
#[derive(Clone)]
pub struct YuvFrame {
    width: u32,
    height: u32,
    y: Arc<[u8]>,
    u: Arc<[u8]>,
    v: Arc<[u8]>,
    pts: Duration,
}

impl std::fmt::Debug for YuvFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YuvFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts", &self.pts)
            .finish_non_exhaustive()
    }
}

/// Chroma plane side for a luma side: I420 rounds odd sizes up.
fn chroma_side(side: u32) -> u32 {
    side.div_ceil(2)
}

impl YuvFrame {
    /// Build a frame from packed planes.
    ///
    /// # Errors
    ///
    /// [`CvError::InvalidDimensions`] when a side is zero or a plane's length
    /// does not match the dimensions.
    pub fn from_planes(
        width: u32,
        height: u32,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        pts: Duration,
    ) -> Result<Self, CvError> {
        let luma = width as usize * height as usize;
        let chroma = chroma_side(width) as usize * chroma_side(height) as usize;
        if luma == 0 || y.len() != luma || u.len() != chroma || v.len() != chroma {
            return Err(CvError::InvalidDimensions { width, height });
        }
        Ok(Self {
            width,
            height,
            y: y.into(),
            u: u.into(),
            v: v.into(),
            pts,
        })
    }

    /// A frame of one flat colour, for tests and fixtures.
    #[must_use]
    pub fn solid(width: u32, height: u32, luma: u8, pts: Duration) -> Self {
        let chroma = chroma_side(width) as usize * chroma_side(height) as usize;
        Self {
            width,
            height,
            y: vec![luma; width as usize * height as usize].into(),
            u: vec![128; chroma].into(),
            v: vec![128; chroma].into(),
            pts,
        }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Presentation time of the access unit this frame came from.
    #[must_use]
    pub fn pts(&self) -> Duration {
        self.pts
    }

    /// The Y plane, row-major, `width` bytes per row.
    #[must_use]
    pub fn luma(&self) -> &[u8] {
        &self.y
    }

    /// The whole frame as RGB.
    #[must_use]
    pub fn to_rgb(&self) -> RgbImage {
        self.crop_rgb(PixelRect::new(0, 0, self.width, self.height))
    }

    /// The pixels inside `rect` (clamped to the frame) as RGB, converted
    /// with BT.601 limited-range coefficients, which is what an H.264
    /// camera stream without colour metadata means. An empty rectangle
    /// yields a 1x1 black image rather than a zero-sized one.
    #[must_use]
    pub fn crop_rgb(&self, rect: PixelRect) -> RgbImage {
        let rect = rect.clamp_to(self.width, self.height);
        if rect.is_empty() {
            return RgbImage::new(1, 1);
        }
        let stride = self.width as usize;
        let chroma_stride = chroma_side(self.width) as usize;
        let mut out = Vec::with_capacity(rect.area() as usize * 3);
        for row in rect.y..rect.bottom() {
            let y_row = row as usize * stride;
            let c_row = (row / 2) as usize * chroma_stride;
            for col in rect.x..rect.right() {
                let c = c_row + (col / 2) as usize;
                let (luma, cb, cr) = (
                    self.y.get(y_row + col as usize).copied().unwrap_or(16),
                    self.u.get(c).copied().unwrap_or(128),
                    self.v.get(c).copied().unwrap_or(128),
                );
                out.extend_from_slice(&bt601_to_rgb(luma, cb, cr));
            }
        }
        RgbImage::from_raw(rect.width, rect.height, out).unwrap_or_else(|| RgbImage::new(1, 1))
    }

    /// A copy of this frame with every pixel `inside` flags set to black
    /// (Y 16, neutral chroma), for analysis masks (adr/0038). A chroma
    /// sample is neutralised when any luma pixel it covers is masked, so no
    /// colour from a masked pixel survives. `inside` is row-major, one flag
    /// per luma pixel; a flag slice of the wrong length masks nothing.
    #[must_use]
    pub fn blanked(&self, inside: &[bool]) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        if inside.len() != w * h {
            return self.clone();
        }
        let chroma_w = chroma_side(self.width) as usize;
        let mut y = self.y.to_vec();
        let mut u = self.u.to_vec();
        let mut v = self.v.to_vec();
        for (i, _) in inside.iter().enumerate().filter(|(_, masked)| **masked) {
            if let Some(px) = y.get_mut(i) {
                *px = 16;
            }
            let c = (i / w / 2) * chroma_w + (i % w) / 2;
            if let Some(px) = u.get_mut(c) {
                *px = 128;
            }
            if let Some(px) = v.get_mut(c) {
                *px = 128;
            }
        }
        Self {
            width: self.width,
            height: self.height,
            y: y.into(),
            u: u.into(),
            v: v.into(),
            pts: self.pts,
        }
    }
}

/// BT.601 limited-range YCbCr to RGB in 16.16 fixed point.
fn bt601_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let c = (i32::from(y) - 16) * 76_309;
    let d = i32::from(cb) - 128;
    let e = i32::from(cr) - 128;
    let clamp = |v: i32| ((v + 32_768) >> 16).clamp(0, 255) as u8;
    [
        clamp(c + 104_597 * e),
        clamp(c - 25_675 * d - 53_279 * e),
        clamp(c + 132_201 * d),
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn plane_lengths_must_match_the_dimensions() {
        assert!(
            YuvFrame::from_planes(4, 2, vec![0; 8], vec![0; 2], vec![0; 2], Duration::ZERO).is_ok()
        );
        assert!(
            YuvFrame::from_planes(4, 2, vec![0; 7], vec![0; 2], vec![0; 2], Duration::ZERO)
                .is_err()
        );
        assert!(YuvFrame::from_planes(0, 2, vec![], vec![], vec![], Duration::ZERO).is_err());
        // Odd sides round the chroma planes up.
        assert!(
            YuvFrame::from_planes(3, 3, vec![0; 9], vec![0; 4], vec![0; 4], Duration::ZERO).is_ok()
        );
    }

    #[test]
    fn limited_range_extremes_map_to_black_and_white() {
        assert_eq!(bt601_to_rgb(16, 128, 128), [0, 0, 0]);
        assert_eq!(bt601_to_rgb(235, 128, 128), [255, 255, 255]);
        let red = bt601_to_rgb(81, 90, 240);
        assert!(red[0] > 240 && red[1] < 20 && red[2] < 20, "{red:?}");
    }

    #[test]
    fn crop_reads_the_requested_pixels() {
        let (w, h) = (8u32, 4u32);
        let mut y = vec![16u8; (w * h) as usize];
        // A white 2x2 block at (4, 2).
        for (row, col) in [(2, 4), (2, 5), (3, 4), (3, 5)] {
            y[row * w as usize + col] = 235;
        }
        let frame =
            YuvFrame::from_planes(w, h, y, vec![128; 8], vec![128; 8], Duration::ZERO).unwrap();
        let crop = frame.crop_rgb(PixelRect::new(4, 2, 2, 2));
        assert_eq!(crop.dimensions(), (2, 2));
        assert!(crop.pixels().all(|p| p.0 == [255, 255, 255]));
        let outside = frame.crop_rgb(PixelRect::new(0, 0, 2, 2));
        assert!(outside.pixels().all(|p| p.0 == [0, 0, 0]));
    }

    #[test]
    fn crop_outside_the_frame_is_one_black_pixel() {
        let frame = YuvFrame::solid(4, 4, 200, Duration::ZERO);
        assert_eq!(
            frame.crop_rgb(PixelRect::new(10, 10, 5, 5)).dimensions(),
            (1, 1)
        );
    }

    proptest! {
        /// Clamping never yields a rectangle that leaves the frame, and a
        /// crop's size is the clamped rectangle's.
        #[test]
        fn clamped_crops_stay_inside(
            w in 1u32..64, h in 1u32..64,
            x in 0u32..80, y in 0u32..80, rw in 0u32..80, rh in 0u32..80,
        ) {
            let rect = PixelRect::new(x, y, rw, rh).clamp_to(w, h);
            prop_assert!(rect.right() <= w && rect.bottom() <= h);
            let frame = YuvFrame::solid(w, h, 128, Duration::ZERO);
            let crop = frame.crop_rgb(PixelRect::new(x, y, rw, rh));
            if rect.is_empty() {
                prop_assert_eq!(crop.dimensions(), (1, 1));
            } else {
                prop_assert_eq!(crop.dimensions(), (rect.width, rect.height));
            }
        }

        #[test]
        fn union_contains_both(
            a in (0u32..100, 0u32..100, 0u32..50, 0u32..50),
            b in (0u32..100, 0u32..100, 0u32..50, 0u32..50),
        ) {
            let a = PixelRect::new(a.0, a.1, a.2, a.3);
            let b = PixelRect::new(b.0, b.1, b.2, b.3);
            let u = a.union(&b);
            prop_assert!(u.contains(&a) && u.contains(&b));
        }
    }
}
