//! Scaling, cropping and encoding still frames.

use std::borrow::Cow;

use image::codecs::jpeg::JpegEncoder;
use image::{RgbImage, imageops};

use crate::analysis::frame::PixelRect;
use crate::error::CvError;

/// The smallest side a thumbnail's crop has where the frame allows: a
/// distant object needs some surroundings to be recognisable.
const MIN_CROP: u32 = 96;

pub(in crate::analysis) fn encode(image: &RgbImage, quality: u8) -> Result<Vec<u8>, CvError> {
    let mut out = Vec::new();
    image.write_with_encoder(JpegEncoder::new_with_quality(&mut out, quality))?;
    Ok(out)
}

/// `image` scaled down so neither side exceeds `max_side`. Never enlarged.
pub(super) fn shrink(image: &RgbImage, max_side: u32) -> Cow<'_, RgbImage> {
    let (w, h) = image.dimensions();
    let longest = w.max(h);
    if longest <= max_side {
        return Cow::Borrowed(image);
    }
    Cow::Owned(imageops::thumbnail(
        image,
        scaled(w, max_side, longest),
        scaled(h, max_side, longest),
    ))
}

/// `side * to / from`, at least 1.
pub(super) fn scaled(side: u32, to: u32, from: u32) -> u32 {
    let scaled = u64::from(side) * u64::from(to) / u64::from(from.max(1));
    u32::try_from(scaled).unwrap_or(u32::MAX).max(1)
}

/// The part of a `width` x `height` frame a thumbnail of `object` shows:
/// the object with a tenth of its size around it, at least [`MIN_CROP`] a
/// side.
pub(super) fn framed(object: PixelRect, width: u32, height: u32) -> PixelRect {
    let widen = |start: u32, len: u32| {
        let pad = (len / 10).max(MIN_CROP.saturating_sub(len).div_ceil(2));
        let from = start.saturating_sub(pad);
        (
            from,
            start
                .saturating_add(len)
                .saturating_add(pad)
                .saturating_sub(from),
        )
    };
    let (x, w) = widen(object.x, object.width);
    let (y, h) = widen(object.y, object.height);
    PixelRect::new(x, y, w, h).clamp_to(width, height)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// A thumbnail's crop always holds the whole object and never
        /// leaves the frame.
        #[test]
        fn a_crop_holds_its_object_inside_the_frame(
            w in 1u32..4000, h in 1u32..4000,
            x in 0u32..4000, y in 0u32..4000, ow in 0u32..4000, oh in 0u32..4000,
        ) {
            let object = PixelRect::new(x, y, ow, oh).clamp_to(w, h);
            let crop = framed(object, w, h);
            prop_assert!(crop.contains(&object));
            prop_assert!(crop.right() <= w && crop.bottom() <= h);
        }

        #[test]
        fn shrinking_fits_keeps_shape_and_never_enlarges(
            w in 1u32..300, h in 1u32..300, max in 1u32..300,
        ) {
            let image = RgbImage::new(w, h);
            let small = shrink(&image, max);
            let (sw, sh) = small.dimensions();
            prop_assert!(sw <= w && sh <= h && sw.max(sh) <= max.max(1));
            // Each side is within a pixel of the exact ratio.
            if w.max(h) > max {
                let exact = f64::from(w.min(h)) * f64::from(max) / f64::from(w.max(h));
                prop_assert!((f64::from(sw.min(sh)) - exact).abs() <= 1.0);
            } else {
                prop_assert_eq!((sw, sh), (w, h));
            }
        }
    }
}
