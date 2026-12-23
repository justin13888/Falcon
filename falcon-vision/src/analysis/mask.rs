//! Analysis masks (adr/0038): the pixels of a camera's frame analysis never
//! sees.
//!
//! Every decoded frame passes through the camera's [`FrameMask`] before
//! motion detection, so masked pixels can produce neither motion regions nor
//! inference crops, and the face stack crops from the masked frame too. The
//! masks are rasterized once per frame size, never per frame.

use std::sync::Arc;

use falcon_core::{MaskConfig, rasterize_polygon};

use super::frame::YuvFrame;

/// A camera's masks, rasterized for the size of the frames it decodes.
#[derive(Debug, Default)]
pub struct FrameMask {
    polygons: Vec<Vec<[f64; 2]>>,
    /// The union of every mask at the last frame size seen, or `None` when
    /// no pixel is masked at that size.
    raster: Option<(u32, u32, Option<Arc<[bool]>>)>,
}

impl FrameMask {
    #[must_use]
    pub fn new(masks: &[MaskConfig]) -> Self {
        Self {
            polygons: masks.iter().map(|m| m.polygon.clone()).collect(),
            raster: None,
        }
    }

    /// Whether the camera has any mask.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.polygons.is_empty()
    }

    /// `frame` with every masked pixel blanked. A camera without masks gets
    /// its frame back untouched, without a copy.
    #[must_use]
    pub fn apply(&mut self, frame: YuvFrame) -> YuvFrame {
        if self.polygons.is_empty() {
            return frame;
        }
        match self.union_for(frame.width(), frame.height()) {
            Some(inside) => frame.blanked(&inside),
            None => frame,
        }
    }

    /// The masked pixels of a `width` x `height` frame, one row-major flag
    /// each, or `None` when no pixel is masked. Rebuilt only when the size
    /// changes.
    pub(super) fn union_for(&mut self, width: u32, height: u32) -> Option<Arc<[bool]>> {
        if let Some((w, h, raster)) = &self.raster
            && (*w, *h) == (width, height)
        {
            return raster.clone();
        }
        let mut union = vec![false; width as usize * height as usize];
        for polygon in &self.polygons {
            let mask = rasterize_polygon(polygon, width, height);
            for (cell, inside) in union.iter_mut().zip(mask.as_slice()) {
                *cell |= *inside;
            }
        }
        let raster: Option<Arc<[bool]>> = union.iter().any(|m| *m).then(|| union.into());
        self.raster = Some((width, height, raster.clone()));
        raster
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;
    use crate::analysis::frame::PixelRect;

    fn mask(polygon: &[[f64; 2]]) -> MaskConfig {
        MaskConfig {
            name: "m".into(),
            polygon: polygon.to_vec(),
        }
    }

    /// A frame where every pixel is bright and coloured, so any pixel that
    /// escapes the mask is visible in its RGB.
    fn bright(width: u32, height: u32) -> YuvFrame {
        let chroma = (width.div_ceil(2) * height.div_ceil(2)) as usize;
        YuvFrame::from_planes(
            width,
            height,
            vec![235; (width * height) as usize],
            vec![90; chroma],
            vec![240; chroma],
            Duration::ZERO,
        )
        .unwrap()
    }

    #[test]
    fn no_masks_return_the_frame_untouched() {
        let mut masks = FrameMask::new(&[]);
        assert!(masks.is_empty());
        let frame = bright(8, 8);
        let out = masks.apply(frame.clone());
        assert_eq!(out.luma(), frame.luma());
    }

    #[test]
    fn the_left_half_mask_blanks_exactly_the_left_half() {
        let mut masks = FrameMask::new(&[mask(&[[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]])]);
        let out = masks.apply(bright(16, 8));
        let rgb = out.to_rgb();
        for (x, _, p) in rgb.enumerate_pixels() {
            if x < 8 {
                assert_eq!(p.0, [0, 0, 0], "masked pixel at x {x}");
            } else {
                assert_ne!(p.0, [0, 0, 0], "unmasked pixel at x {x}");
            }
        }
    }

    #[test]
    fn overlapping_masks_union() {
        let mut masks = FrameMask::new(&[
            mask(&[[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]]),
            mask(&[[0.25, 0.0], [1.0, 0.0], [1.0, 1.0], [0.25, 1.0]]),
        ]);
        let rgb = masks.apply(bright(16, 8)).to_rgb();
        assert!(rgb.pixels().all(|p| p.0 == [0, 0, 0]));
    }

    /// A size change re-rasterizes rather than applying a stale mask.
    #[test]
    fn a_new_frame_size_is_rerasterized() {
        let mut masks = FrameMask::new(&[mask(&[[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]])]);
        let _ = masks.apply(bright(16, 8));
        let rgb = masks.apply(bright(32, 4)).to_rgb();
        assert_eq!(rgb.get_pixel(15, 2).0, [0, 0, 0]);
        assert_ne!(rgb.get_pixel(16, 2).0, [0, 0, 0]);
    }

    proptest! {
        /// adr/0038: no pixel a mask covers survives into what inference
        /// sees, whatever the frame's content, size or the mask's shape.
        #[test]
        fn masked_pixels_never_reach_a_crop(
            w in 2u32..48, h in 2u32..48,
            luma in proptest::collection::vec(any::<u8>(), 48 * 48),
            chroma in any::<(u8, u8)>(),
            poly in proptest::collection::vec((0.0f64..=1.0, 0.0f64..=1.0), 3..7),
        ) {
            let c = (w.div_ceil(2) * h.div_ceil(2)) as usize;
            let frame = YuvFrame::from_planes(
                w, h, luma[..(w * h) as usize].to_vec(), vec![chroma.0; c], vec![chroma.1; c],
                Duration::ZERO,
            ).unwrap();
            let polygon: Vec<[f64; 2]> = poly.iter().map(|&(x, y)| [x, y]).collect();
            let raster = rasterize_polygon(&polygon, w, h);
            let mut masks = FrameMask::new(&[mask(&polygon)]);
            let rgb = masks.apply(frame).crop_rgb(PixelRect::new(0, 0, w, h));
            for (x, y, p) in rgb.enumerate_pixels() {
                if raster.contains(x, y) {
                    prop_assert_eq!(p.0, [0, 0, 0]);
                }
            }
        }
    }
}
