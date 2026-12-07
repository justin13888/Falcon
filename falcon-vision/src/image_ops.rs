//! Image preprocessing helpers used by the ORT detectors.
//!
//! YOLO-family models expect a square, letterboxed image normalized to
//! `[0, 1]` floats in CHW order. ArcFace expects a 112x112 RGB crop
//! (sometimes centred crop, sometimes aligned by 5-point landmarks).

use image::{DynamicImage, ImageBuffer, Rgb};
use ndarray::Array4;

use crate::error::CvError;

/// Letterbox `image` to a `target x target` square. Returns the resized
/// image and the (scale, pad_x, pad_y) that map (target px) back to
/// (source px) coordinates -- used to undo letterbox on the model output.
#[must_use]
pub(crate) fn letterbox(image: &DynamicImage, target: u32) -> (DynamicImage, f32, u32, u32) {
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
/// `[0, 1]` (`x / 255`). Used by the YOLO and RetinaFace detectors, whose
/// preprocessing shares this convention (cv/detection.md, cv/face.md).
///
/// # Errors
///
/// [`CvError::InvalidDimensions`] if the image exceeds `side` on either axis
/// (see [`rgb_to_tensor_scaled`]).
pub(crate) fn rgb_to_tensor(image: &DynamicImage, side: u32) -> Result<Array4<f32>, CvError> {
    // value = x * (1/255) + 0.0  ⇒  [0, 1].
    rgb_to_tensor_scaled(image, side, 1.0 / 255.0, 0.0)
}

/// Convert an RGB face crop into a `(1, 3, H, W)` f32 tensor normalized to
/// `[-1, 1]` via the ArcFace/InsightFace convention `(x/255 − 0.5) / 0.5`
/// (equivalently mean 127.5, std 127.5). This is the pinned ArcFace input
/// normalization (cv/face.md D1): `x = 0 → −1`, `x = 255 → +1`, and a
/// mid-grey `x = 128 → ≈0.00392`. Feeding `[0, 1]` inputs to a standard
/// `arcface.onnx` export silently degrades embeddings, so the convention is
/// pinned here rather than left per-model.
///
/// # Errors
///
/// [`CvError::InvalidDimensions`] if the image exceeds `side` on either axis
/// (see [`rgb_to_tensor_scaled`]).
pub(crate) fn rgb_to_tensor_arcface(
    image: &DynamicImage,
    side: u32,
) -> Result<Array4<f32>, CvError> {
    // (x/255 − 0.5)/0.5 = x * (1/127.5) − 1.0.
    rgb_to_tensor_scaled(image, side, 1.0 / 127.5, -1.0)
}

/// Convert a letterboxed RGB image into a `(1, 3, H, W)` f32 tensor with
/// SCRFD's InsightFace normalization `(x − 127.5) / 128`, so `x = 0 → −0.996`
/// and `x = 255 → +0.996` ([cv/face.md] `OrtScrfdDetector`).
///
/// # Errors
///
/// [`CvError::InvalidDimensions`] if the image exceeds `side` on either axis
/// (see [`rgb_to_tensor_scaled`]).
pub(crate) fn rgb_to_tensor_scrfd(image: &DynamicImage, side: u32) -> Result<Array4<f32>, CvError> {
    // (x − 127.5)/128 = x * (1/128) − 127.5/128.
    rgb_to_tensor_scaled(image, side, 1.0 / 128.0, -127.5 / 128.0)
}

/// Core RGB → `(1, 3, H, W)` CHW tensorizer applying the affine map
/// `value = x * scale + bias` to every 8-bit channel value. Callers pick the
/// `(scale, bias)` for their model's normalization ([`rgb_to_tensor`] for
/// `[0, 1]`, [`rgb_to_tensor_arcface`] for `[-1, 1]`).
///
/// The tensor is `side × side`; an image **larger** than `side` on either
/// axis is a [`CvError::InvalidDimensions`] error — indexing a `side`-sized
/// buffer with a wider image would silently wrap rows (corrupting the
/// tensor) and a taller one would panic. This is a shared primitive
/// (cv/detection.md), so the contract is checked here, not left to each
/// caller's letterbox/resize discipline. A smaller image remains legal and
/// is zero-padded on the bottom/right.
fn rgb_to_tensor_scaled(
    image: &DynamicImage,
    side: u32,
    scale: f32,
    bias: f32,
) -> Result<Array4<f32>, CvError> {
    if image.width() > side || image.height() > side {
        return Err(CvError::InvalidDimensions {
            width: image.width(),
            height: image.height(),
        });
    }
    let rgb = image.to_rgb8();
    let h = side as usize;
    let w = side as usize;
    let mut data = vec![0.0f32; 3 * h * w];
    // CHW layout: data[c*h*w + y*w + x]
    for (x, y, pixel) in rgb.enumerate_pixels() {
        let r = f32::from(pixel.0[0]).mul_add(scale, bias);
        let g = f32::from(pixel.0[1]).mul_add(scale, bias);
        let b = f32::from(pixel.0[2]).mul_add(scale, bias);
        let xi = x as usize;
        let yi = y as usize;
        let plane = h * w;
        // In bounds: the dimension check above guarantees xi < w and yi < h.
        #[allow(clippy::indexing_slicing)]
        {
            data[yi * w + xi] = r;
            data[plane + yi * w + xi] = g;
            data[2 * plane + yi * w + xi] = b;
        }
    }
    // Shape is statically `(1, 3, h, w)` matching `data.len() = 3*h*w`.
    Ok(Array4::from_shape_vec((1, 3, h, w), data).unwrap_or_else(|_| Array4::zeros((1, 3, h, w))))
}

/// Inverse of [`letterbox`]: map a bounding box from network coordinates
/// back to source coordinates.
#[must_use]
pub(crate) fn unletterbox_bbox(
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

/// Inverse of [`letterbox`] for a single `(x, y)` point (a facial landmark):
/// map network coordinates back to source-image pixels with the same
/// `(v - pad)/scale` transform and clamp used by [`unletterbox_bbox`]. Used to
/// carry RetinaFace's 5-point landmarks into source coordinates ([cv/face.md]
/// `OrtRetinaFaceDetector`).
#[must_use]
pub(crate) fn unletterbox_point(
    x: f32,
    y: f32,
    scale: f32,
    pad_x: u32,
    pad_y: u32,
    src_w: u32,
    src_h: u32,
) -> [f32; 2] {
    let px = ((x - pad_x as f32) / scale).clamp(0.0, (src_w as f32) - 1.0);
    let py = ((y - pad_y as f32) / scale).clamp(0.0, (src_h as f32) - 1.0);
    [px, py]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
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

    /// An image larger than `side` used to silently wrap rows (wider) or
    /// panic (taller); it is now a typed error (cv/pipeline.md `CvError`).
    #[test]
    fn rgb_to_tensor_rejects_oversized_images() {
        let wide = DynamicImage::new_rgb8(65, 64);
        assert!(matches!(
            rgb_to_tensor(&wide, 64),
            Err(CvError::InvalidDimensions {
                width: 65,
                height: 64
            })
        ));
        let tall = DynamicImage::new_rgb8(64, 65);
        assert!(matches!(
            rgb_to_tensor(&tall, 64),
            Err(CvError::InvalidDimensions {
                width: 64,
                height: 65
            })
        ));
        let big_crop = DynamicImage::new_rgb8(200, 200);
        assert!(rgb_to_tensor_arcface(&big_crop, 112).is_err());
    }

    /// A smaller image stays legal: it is zero-padded bottom/right (the
    /// letterboxed inputs are always exactly `side`, but the contract
    /// tolerates under-sized input).
    #[test]
    fn rgb_to_tensor_pads_smaller_images_with_zeros() {
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(2, 2, Rgb([255, 255, 255])));
        let t = rgb_to_tensor(&img, 4).unwrap();
        assert_eq!(t.shape(), &[1, 3, 4, 4]);
        assert!((t[[0, 0, 0, 0]] - 1.0).abs() < 1e-6);
        assert!(t[[0, 0, 3, 3]].abs() < 1e-6, "padding must be zero");
    }

    #[test]
    fn rgb_to_tensor_shape_is_one_three_h_w() {
        let img = DynamicImage::new_rgb8(64, 64);
        let t = rgb_to_tensor(&img, 64).unwrap();
        assert_eq!(t.shape(), &[1, 3, 64, 64]);
    }

    #[test]
    fn rgb_to_tensor_maps_pixels_to_unit_interval() {
        // A constant mid-grey image maps to 128/255 ≈ 0.50196 under the [0, 1]
        // convention used by the YOLO / RetinaFace detectors.
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(4, 4, Rgb([128, 128, 128])));
        let t = rgb_to_tensor(&img, 4).unwrap();
        for v in t.iter() {
            assert!(
                (v - 128.0 / 255.0).abs() < 1e-6,
                "expected ~0.50196, got {v}"
            );
        }
    }

    /// Reference check for cv/face.md D1: the ArcFace preprocessing maps 8-bit
    /// pixels through `(x/255 − 0.5)/0.5` onto `[-1, 1]`. A constant-128 image
    /// must land at `(128/255 − 0.5)/0.5 ≈ 0.00392` — the exact bug the [0, 1]
    /// path (V1) got wrong.
    #[test]
    fn rgb_to_tensor_arcface_maps_pixels_to_signed_unit_interval() {
        let expected_mid = (128.0f32 / 255.0 - 0.5) / 0.5; // ≈ 0.00392
        let mid = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(4, 4, Rgb([128, 128, 128])));
        let t = rgb_to_tensor_arcface(&mid, 4).unwrap();
        for v in t.iter() {
            assert!(
                (v - expected_mid).abs() < 1e-6,
                "mid-grey must map to ~0.00392, got {v}"
            );
        }
        // Endpoints: 0 → −1, 255 → +1.
        let black = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(2, 2, Rgb([0, 0, 0])));
        for v in rgb_to_tensor_arcface(&black, 2).unwrap().iter() {
            assert!((v + 1.0).abs() < 1e-6, "black must map to −1, got {v}");
        }
        let white = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(2, 2, Rgb([255, 255, 255])));
        for v in rgb_to_tensor_arcface(&white, 2).unwrap().iter() {
            assert!((v - 1.0).abs() < 1e-6, "white must map to +1, got {v}");
        }
    }

    /// SCRFD's `(x − 127.5) / 128`, pinned as literals rather than the
    /// formula: 0 → −0.99609375, 127 and 128 straddle zero by 1/256, and
    /// 255 → +0.99609375. Distinct values per channel pin the RGB plane
    /// order too, and the zero-padded tail stays 0, not the bias.
    #[test]
    fn rgb_to_tensor_scrfd_centres_pixels_on_127_5_over_128() {
        let mut img = ImageBuffer::from_pixel(2, 1, Rgb([0u8, 128, 255]));
        img.put_pixel(1, 0, Rgb([127, 127, 127]));
        let t = rgb_to_tensor_scrfd(&DynamicImage::ImageRgb8(img), 2).unwrap();
        let close = |got: f32, want: f32| (got - want).abs() < 1e-6;
        assert!(close(t[[0, 0, 0, 0]], -0.996_093_75), "{}", t[[0, 0, 0, 0]]);
        assert!(close(t[[0, 1, 0, 0]], 0.003_906_25), "{}", t[[0, 1, 0, 0]]);
        assert!(close(t[[0, 2, 0, 0]], 0.996_093_75), "{}", t[[0, 2, 0, 0]]);
        for c in 0..3 {
            assert!(close(t[[0, c, 0, 1]], -0.003_906_25), "{}", t[[0, c, 0, 1]]);
            assert!(close(t[[0, c, 1, 0]], 0.0), "padding: {}", t[[0, c, 1, 0]]);
        }
    }

    #[test]
    fn unletterbox_point_round_trips_center() {
        let img = DynamicImage::new_rgb8(640, 480);
        let (_, scale, pad_x, pad_y) = letterbox(&img, 640);
        // Center of the letterboxed image maps to the center of the source.
        let p = unletterbox_point(320.0, 320.0, scale, pad_x, pad_y, 640, 480);
        assert!((p[0] - 320.0).abs() < 2.0, "x: {}", p[0]);
        assert!((p[1] - 240.0).abs() < 2.0, "y: {}", p[1]);
    }
}
