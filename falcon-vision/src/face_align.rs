//! Five-point face alignment (cv/face.md D4): the similarity transform that
//! puts a detector's landmarks on the template ArcFace was trained on, and
//! the 112x112 crop it cuts.
//!
//! Every embedding is computed from this crop, enrolled and live alike. A
//! plain box crop embeds differently, so the two are never compared.

use image::{DynamicImage, Rgb, RgbImage};

/// Side of the aligned crop, ArcFace's input.
const ALIGNED_SIDE: u32 = 112;

/// Where ArcFace expects the landmarks in the crop, in
/// [`FaceDetection::landmarks`](crate::FaceDetection::landmarks) order: the
/// InsightFace reference template.
const TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

/// Least mean squared distance, in square pixels, of the landmarks from
/// their centre. Below it they are practically one point, and no rotation or
/// scale can be read from them.
const MIN_SPREAD: f32 = 1.0;

/// Most source samples averaged per output pixel, each way.
const MAX_SAMPLES: u32 = 16;

/// Maps the crop's pixels back to the source image: a rotation and scale
/// `(re, im)`, taken as a complex number, about the two centres.
#[derive(Debug, Clone, Copy)]
struct CropToSource {
    re: f32,
    im: f32,
    crop_centre: [f32; 2],
    source_centre: [f32; 2],
}

impl CropToSource {
    /// Invert the least-squares similarity from `landmarks` to the template.
    /// `None` when the landmarks determine none.
    fn estimate(landmarks: &[[f32; 2]; 5]) -> Option<Self> {
        let source_centre = centre(landmarks);
        let crop_centre = centre(&TEMPLATE);
        // Over complex numbers the least-squares map `q = a * p` between
        // centred point sets is `a = sum(conj(p) * q) / sum(|p|^2)`. It has
        // no reflection by construction.
        let (mut re, mut im, mut spread) = (0.0f32, 0.0f32, 0.0f32);
        for (p, q) in landmarks.iter().zip(&TEMPLATE) {
            let (px, py) = (p[0] - source_centre[0], p[1] - source_centre[1]);
            let (qx, qy) = (q[0] - crop_centre[0], q[1] - crop_centre[1]);
            re += px * qx + py * qy;
            im += px * qy - py * qx;
            spread += px * px + py * py;
        }
        let norm = re * re + im * im;
        // Written to refuse NaN too.
        if !(spread >= MIN_SPREAD * 5.0 && spread.is_finite() && norm.is_finite() && norm > 0.0) {
            return None;
        }
        // 1/a = spread * conj(re + i*im) / |re + i*im|^2.
        let inverse = Self {
            re: re * spread / norm,
            im: -im * spread / norm,
            crop_centre,
            source_centre,
        };
        (inverse.re.is_finite() && inverse.im.is_finite()).then_some(inverse)
    }

    fn apply(&self, x: f32, y: f32) -> [f32; 2] {
        let (dx, dy) = (x - self.crop_centre[0], y - self.crop_centre[1]);
        [
            self.source_centre[0] + self.re * dx - self.im * dy,
            self.source_centre[1] + self.im * dx + self.re * dy,
        ]
    }

    /// Source pixels one crop pixel spans.
    fn step(&self) -> f32 {
        self.re.hypot(self.im)
    }
}

fn centre(points: &[[f32; 2]; 5]) -> [f32; 2] {
    let sum = points
        .iter()
        .fold([0.0, 0.0], |s, p| [s[0] + p[0], s[1] + p[1]]);
    [sum[0] / 5.0, sum[1] / 5.0]
}

/// Cut the aligned 112x112 crop of the face whose `landmarks` lie in
/// `image`. Parts of the crop outside the image are black, as in the
/// reference implementation. `None` when the landmarks fix no alignment
/// (they coincide or are not finite).
#[must_use]
pub fn align_face(image: &DynamicImage, landmarks: &[[f32; 2]; 5]) -> Option<DynamicImage> {
    let map = CropToSource::estimate(landmarks)?;
    let converted;
    let source = match image.as_rgb8() {
        Some(rgb) => rgb,
        None => {
            converted = image.to_rgb8();
            &converted
        }
    };
    // One bilinear sample per pixel at about the source's own scale, as the
    // reference does; a face much larger than the crop is averaged over the
    // pixels each output pixel covers, or it would alias.
    let samples = (map.step().round() as u32).clamp(1, MAX_SAMPLES);
    let weight = 1.0 / (samples * samples) as f32;
    let offset = |i: u32| (i as f32 + 0.5) / samples as f32 - 0.5;
    let crop = RgbImage::from_fn(ALIGNED_SIDE, ALIGNED_SIDE, |x, y| {
        let mut sum = [0.0f32; 3];
        for j in 0..samples {
            for i in 0..samples {
                let [sx, sy] = map.apply(x as f32 + offset(i), y as f32 + offset(j));
                for (total, value) in sum.iter_mut().zip(bilinear(source, sx, sy)) {
                    *total += value;
                }
            }
        }
        Rgb(sum.map(|v| (v * weight).round() as u8))
    });
    Some(DynamicImage::ImageRgb8(crop))
}

/// The bilinear sample at `(x, y)`, pixel centres at whole coordinates.
/// Neighbours outside the image count as black.
fn bilinear(image: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let mut out = [0.0f32; 3];
    for (dx, dy, weight) in [
        (0.0, 0.0, (1.0 - fx) * (1.0 - fy)),
        (1.0, 0.0, fx * (1.0 - fy)),
        (0.0, 1.0, (1.0 - fx) * fy),
        (1.0, 1.0, fx * fy),
    ] {
        let (px, py) = (x0 + dx, y0 + dy);
        if px < 0.0 || py < 0.0 {
            continue;
        }
        if let Some(pixel) = image.get_pixel_checked(px as u32, py as u32) {
            for (total, channel) in out.iter_mut().zip(pixel.0) {
                *total += weight * f32::from(channel);
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The template under a rotation, scale and shift: a face as a camera
    /// might see it.
    fn posed(angle: f32, scale: f32, shift: [f32; 2]) -> [[f32; 2]; 5] {
        let c = centre(&TEMPLATE);
        let (sin, cos) = angle.sin_cos();
        TEMPLATE.map(|[x, y]| {
            let (dx, dy) = (scale * (x - c[0]), scale * (y - c[1]));
            [
                cos * dx - sin * dy + shift[0],
                sin * dx + cos * dy + shift[1],
            ]
        })
    }

    /// A white frame with a coloured dot of `radius` on each landmark.
    fn dotted(side: u32, landmarks: &[[f32; 2]; 5], radius: f32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(side, side, |x, y| {
            landmarks
                .iter()
                .zip(DOTS)
                .find(|(p, _)| (x as f32 - p[0]).hypot(y as f32 - p[1]) <= radius)
                .map_or(Rgb([255; 3]), |(_, colour)| Rgb(colour))
        }))
    }

    const DOTS: [[u8; 3]; 5] = [
        [200, 0, 0],
        [0, 200, 0],
        [0, 0, 200],
        [200, 200, 0],
        [0, 200, 200],
    ];

    fn assert_dots_on_template(crop: &DynamicImage) {
        let crop = crop.to_rgb8();
        assert_eq!(crop.dimensions(), (112, 112));
        for ([x, y], colour) in TEMPLATE.iter().zip(DOTS) {
            let got = crop.get_pixel(x.round() as u32, y.round() as u32).0;
            for (g, want) in got.iter().zip(colour) {
                assert!(g.abs_diff(want) <= 12, "at {x},{y}: {got:?} != {colour:?}");
            }
        }
    }

    /// Landmarks already on the template cut the image's top-left 112x112
    /// unchanged: no shift, no resampling, no channel swap.
    #[test]
    fn a_face_on_the_template_is_cut_unchanged() {
        let image = RgbImage::from_fn(130, 120, |x, y| Rgb([x as u8, y as u8, (x ^ y) as u8]));
        let crop = align_face(&DynamicImage::ImageRgb8(image.clone()), &TEMPLATE)
            .unwrap()
            .to_rgb8();
        for (x, y, pixel) in crop.enumerate_pixels() {
            for (got, want) in pixel.0.iter().zip(image.get_pixel(x, y).0) {
                assert!(got.abs_diff(want) <= 1, "{x},{y}");
            }
        }
    }

    /// An upside-down face comes out upright: every landmark on its own
    /// template point, not merely the box covered.
    #[test]
    fn a_rotated_face_is_turned_upright() {
        let landmarks = posed(std::f32::consts::PI, 2.0, [200.0, 200.0]);
        assert_dots_on_template(&align_face(&dotted(400, &landmarks, 6.0), &landmarks).unwrap());
    }

    /// Shrinking averages: a one-pixel checkerboard, which sampling single
    /// points would keep as noise, becomes grey.
    #[test]
    fn a_large_face_is_averaged_down() {
        let board = RgbImage::from_fn(1200, 1200, |x, y| Rgb([((x + y) % 2 * 255) as u8; 3]));
        let landmarks = posed(0.0, 8.0, [600.0, 600.0]);
        let crop = align_face(&DynamicImage::ImageRgb8(board), &landmarks)
            .unwrap()
            .to_rgb8();
        for pixel in crop.pixels() {
            assert!(pixel.0[0].abs_diff(127) <= 16, "{pixel:?}");
        }
    }

    #[test]
    fn what_lies_outside_the_image_is_black() {
        let white = DynamicImage::ImageRgb8(RgbImage::from_pixel(112, 112, Rgb([255; 3])));
        // Template coordinates less 56: the crop's left and top halves are
        // off the image.
        let landmarks = TEMPLATE.map(|[x, y]| [x - 56.0, y - 56.0]);
        let crop = align_face(&white, &landmarks).unwrap().to_rgb8();
        assert_eq!(crop.get_pixel(10, 10).0, [0; 3]);
        assert_eq!(crop.get_pixel(100, 100).0, [255; 3]);
    }

    #[test]
    fn landmarks_that_fix_no_alignment_are_refused() {
        let image = DynamicImage::new_rgb8(64, 64);
        for landmarks in [[[5.0, 5.0]; 5], [[f32::NAN; 2]; 5], [[f32::INFINITY; 2]; 5]] {
            assert!(align_face(&image, &landmarks).is_none());
        }
    }

    proptest! {
        /// Any pose is undone exactly: the estimated map sends each
        /// template point back to the landmark it came from.
        #[test]
        fn any_similarity_is_recovered(
            angle in -3.1f32..3.1,
            scale in 0.2f32..15.0,
            x in 0.0f32..2000.0,
            y in 0.0f32..2000.0,
        ) {
            let landmarks = posed(angle, scale, [x, y]);
            let map = CropToSource::estimate(&landmarks).unwrap();
            for (t, p) in TEMPLATE.iter().zip(&landmarks) {
                let got = map.apply(t[0], t[1]);
                prop_assert!((got[0] - p[0]).abs() < 0.05 && (got[1] - p[1]).abs() < 0.05);
            }
        }
    }

    proptest! {
        // Each case warps a whole crop.
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// No landmarks a detector could emit panic or stall the warp.
        #[test]
        fn arbitrary_landmarks_never_panic(
            points in prop::array::uniform5(prop::array::uniform2(-1.0e4f32..1.0e4)),
        ) {
            if let Some(crop) = align_face(&DynamicImage::new_rgb8(32, 32), &points) {
                prop_assert_eq!((crop.width(), crop.height()), (112, 112));
            }
        }
    }
}
