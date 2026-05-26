//! Image preprocessing helpers used by the ORT detectors.
//!
//! YOLO-family models expect a square, letterboxed image normalized to
//! `[0, 1]` floats in CHW order. ArcFace expects a 112x112 RGB crop
//! (sometimes centred crop, sometimes aligned by 5-point landmarks).

use image::{DynamicImage, ImageBuffer, Rgb};
use ndarray::Array4;

/// Letterbox `image` to a `target x target` square. Returns the resized
/// image and the (scale, pad_x, pad_y) that map (target px) back to
/// (source px) coordinates -- used to undo letterbox on the model output.
#[must_use]
pub fn letterbox(image: &DynamicImage, target: u32) -> (DynamicImage, f32, u32, u32) {
    let (w, h) = (image.width(), image.height());
    let scale = (target as f32 / w as f32).min(target as f32 / h as f32);
    let new_w = ((w as f32 * scale).round() as u32).min(target);
    let new_h = ((h as f32 * scale).round() as u32).min(target);
    let resized = image.resize_exact(new_w, new_h, image::imageops::FilterType::Triangle);
    let mut canvas: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(target, target, Rgb([114, 114, 114]));
    let pad_x = (target - new_w) / 2;
    let pad_y = (target - new_h) / 2;
    image::imageops::overlay(
        &mut canvas,
        &resized.to_rgb8(),
        i64::from(pad_x),
        i64::from(pad_y),
    );
    (DynamicImage::ImageRgb8(canvas), scale, pad_x, pad_y)
}

/// Convert a letterboxed RGB image into a `(1, 3, H, W)` f32 tensor in
/// `[0, 1]`.
#[must_use]
pub fn rgb_to_tensor(image: &DynamicImage, side: u32) -> Array4<f32> {
    let rgb = image.to_rgb8();
    let h = side as usize;
    let w = side as usize;
    let mut data = vec![0.0f32; 3 * h * w];
    // CHW layout: data[c*h*w + y*w + x]
    for (x, y, pixel) in rgb.enumerate_pixels() {
        let r = f32::from(pixel.0[0]) / 255.0;
        let g = f32::from(pixel.0[1]) / 255.0;
        let b = f32::from(pixel.0[2]) / 255.0;
        let xi = x as usize;
        let yi = y as usize;
        let plane = h * w;
        #[allow(clippy::indexing_slicing)]
        {
            data[yi * w + xi] = r;
            data[plane + yi * w + xi] = g;
            data[2 * plane + yi * w + xi] = b;
        }
    }
    // Shape is statically `(1, 3, h, w)` matching `data.len() = 3*h*w`.
    Array4::from_shape_vec((1, 3, h, w), data).unwrap_or_else(|_| Array4::zeros((1, 3, h, w)))
}

/// Inverse of [`letterbox`]: map a bounding box from network coordinates
/// back to source coordinates.
#[must_use]
pub fn unletterbox_bbox(
    bbox: [f32; 4],
    scale: f32,
    pad_x: u32,
    pad_y: u32,
    src_w: u32,
    src_h: u32,
) -> [f32; 4] {
    let pad_x = pad_x as f32;
    let pad_y = pad_y as f32;
    let xmin = ((bbox[0] - pad_x) / scale).clamp(0.0, (src_w as f32) - 1.0);
    let ymin = ((bbox[1] - pad_y) / scale).clamp(0.0, (src_h as f32) - 1.0);
    let xmax = ((bbox[2] - pad_x) / scale).clamp(0.0, (src_w as f32) - 1.0);
    let ymax = ((bbox[3] - pad_y) / scale).clamp(0.0, (src_h as f32) - 1.0);
    [xmin, ymin, xmax, ymax]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_preserves_aspect_ratio() {
        let img = DynamicImage::new_rgb8(320, 160);
        let (lb, scale, pad_x, pad_y) = letterbox(&img, 640);
        assert_eq!(lb.width(), 640);
        assert_eq!(lb.height(), 640);
        // 320x160 fits at 2x scaling into 640x320; pad_y == (640-320)/2 == 160
        assert!((scale - 2.0).abs() < 1e-6);
        assert_eq!(pad_x, 0);
        assert_eq!(pad_y, 160);
    }

    #[test]
    fn unletterbox_round_trips_corner() {
        let img = DynamicImage::new_rgb8(640, 480);
        let (_, scale, pad_x, pad_y) = letterbox(&img, 640);
        let lb = [
            pad_x as f32,
            pad_y as f32,
            640.0 - pad_x as f32,
            640.0 - pad_y as f32,
        ];
        let recovered = unletterbox_bbox(lb, scale, pad_x, pad_y, 640, 480);
        // (corner of the letterboxed region) ~= (0, 0, src_w-1, src_h-1)
        assert!(recovered[0].abs() < 1.5);
        assert!(recovered[1].abs() < 1.5);
        assert!((recovered[2] - 639.0).abs() < 1.5);
        assert!((recovered[3] - 479.0).abs() < 1.5);
    }

    #[test]
    fn rgb_to_tensor_shape_is_one_three_h_w() {
        let img = DynamicImage::new_rgb8(64, 64);
        let t = rgb_to_tensor(&img, 64);
        assert_eq!(t.shape(), &[1, 3, 64, 64]);
    }
}
