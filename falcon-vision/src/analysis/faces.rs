//! Faces on tracked people only (adr/0011-cpu-only-analysis.pkl): the face
//! detector runs on a confirmed `person` track's crop, never the whole
//! frame, so a scene without people costs no face inference at all.
//!
//! That a face is there is always recorded; whose it is only when several
//! usable frames agree (adr/0074).

mod tally;
mod worker;

use std::sync::Arc;

use falcon_core::FaceMemory;
use image::DynamicImage;
use tracing::debug;

pub(super) use self::worker::{FaceWatch, Moment};
use super::frame::{PixelRect, YuvFrame};
use crate::detector::BoundingBox;
use crate::error::CvError;
use crate::face::{FaceDetector, FaceEmbedder, FaceEmbedding, FaceMatcher, FaceVerdict};
use crate::face_align::align_face;

/// What a face must be like to be recognised by, and how often (adr/0074).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceRules {
    /// Least length of the face's shorter side, in frame pixels.
    pub min_size: f32,
    /// Least sharpness of the aligned face: the variance of its Laplacian.
    pub min_sharpness: f32,
    /// Least confidence of the detector that it is a face.
    pub min_confidence: f32,
    /// Frames that must agree on whose it is.
    pub match_frames: u32,
}

impl Default for FaceRules {
    fn default() -> Self {
        Self {
            min_size: 40.0,
            min_sharpness: 30.0,
            min_confidence: 0.65,
            match_frames: 3,
        }
    }
}

/// The face stack run on tracked people.
#[derive(Clone)]
pub struct FaceStack {
    pub detector: Arc<dyn FaceDetector>,
    pub embedder: Arc<dyn FaceEmbedder>,
    pub matcher: Arc<dyn FaceMatcher>,
    pub rules: FaceRules,
    /// Where the faces of people not recognised are kept; `None` keeps none.
    pub memory: Option<Arc<dyn FaceMemory>>,
}

impl std::fmt::Debug for FaceStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaceStack")
            .field("detector", &self.detector.name())
            .field("embedder", &self.embedder.name())
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// A face found on a person.
struct SeenFace {
    /// In frame pixels.
    bbox: BoundingBox,
    confidence: f32,
    /// How good a view it is, to rank one person's by.
    quality: f32,
    /// The aligned crop, when the face can be recognised by it.
    usable: Option<DynamicImage>,
}

/// The pixel rectangle a box covers, at least one pixel each way.
fn rect_of(b: &BoundingBox) -> PixelRect {
    PixelRect::new(
        b.xmin.max(0.0) as u32,
        b.ymin.max(0.0) as u32,
        (b.xmax - b.xmin).max(1.0) as u32,
        (b.ymax - b.ymin).max(1.0) as u32,
    )
}

impl FaceStack {
    /// The most confident face inside `person` (a box in `frame`). A failed
    /// detection is logged and finds none: the caller looks again on a later
    /// frame.
    async fn find(&self, frame: &YuvFrame, person: &BoundingBox) -> Option<SeenFace> {
        let rect = rect_of(person);
        let crop = DynamicImage::ImageRgb8(frame.crop_rgb(rect));
        let found = match self.detector.detect_faces(crop.clone()).await {
            Ok(found) => found,
            Err(e) => {
                debug!(error = %e, "face detection failed on a person crop");
                return None;
            }
        };
        let face = found
            .into_iter()
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence))?;
        let size = (face.bbox.xmax - face.bbox.xmin).min(face.bbox.ymax - face.bbox.ymin);
        // Written to refuse NaN too.
        let promising = size >= self.rules.min_size && face.confidence >= self.rules.min_confidence;
        let usable = face
            .landmarks
            .filter(|_| promising)
            .and_then(|landmarks| align_face(&crop, &landmarks))
            .filter(|aligned| sharpness(aligned) >= self.rules.min_sharpness);
        Some(SeenFace {
            bbox: BoundingBox {
                xmin: face.bbox.xmin + rect.x as f32,
                ymin: face.bbox.ymin + rect.y as f32,
                xmax: face.bbox.xmax + rect.x as f32,
                ymax: face.bbox.ymax + rect.y as f32,
            },
            confidence: face.confidence,
            quality: face.confidence * size,
            usable,
        })
    }

    /// Embed an aligned face and compare it with everyone enrolled.
    async fn judge(&self, aligned: DynamicImage) -> Result<(FaceEmbedding, FaceVerdict), CvError> {
        let embedding = self.embedder.embed(aligned).await?;
        let verdict = self.matcher.match_face(&embedding).await?;
        Ok((embedding, verdict))
    }
}

/// How sharp `image` is: the variance of its Laplacian over the luma, which
/// blur lowers. Only images of one size compare.
fn sharpness(image: &DynamicImage) -> f32 {
    let luma = image.to_luma8();
    let row_len = luma.width() as usize;
    if row_len < 3 {
        return 0.0;
    }
    let rows: Vec<&[u8]> = luma.as_raw().chunks_exact(row_len).collect();
    let (mut n, mut sum, mut squares) = (0.0f64, 0.0f64, 0.0f64);
    for window in rows.windows(3) {
        let [above, row, below] = window else {
            continue;
        };
        for ((beside, up), down) in row
            .windows(3)
            .zip(above.iter().skip(1))
            .zip(below.iter().skip(1))
        {
            let [left, centre, right] = beside else {
                continue;
            };
            let around = i32::from(*left) + i32::from(*right) + i32::from(*up) + i32::from(*down);
            let edge = f64::from(around - 4 * i32::from(*centre));
            n += 1.0;
            sum += edge;
            squares += edge * edge;
        }
    }
    if n == 0.0 {
        return 0.0;
    }
    let mean = sum / n;
    (squares / n - mean * mean) as f32
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::face::{
        FaceDetection, MockFaceEmbedder, MockFaceMatcher, StubFaceDetector, StubFaceEmbedder,
    };

    const LENIENT: FaceRules = FaceRules {
        min_size: 0.0,
        min_sharpness: 0.0,
        min_confidence: 0.0,
        match_frames: 1,
    };

    const LANDMARKS: [[f32; 2]; 5] = [
        [20.0, 20.0],
        [40.0, 22.0],
        [30.0, 32.0],
        [22.0, 44.0],
        [38.0, 45.0],
    ];

    /// A 160x120 frame brightening to the right, and a person in it.
    fn scene() -> (YuvFrame, BoundingBox) {
        let luma = (0..120)
            .flat_map(|_| (0..160).map(|x| 40 + x as u8))
            .collect();
        let chroma = vec![128; 80 * 60];
        let frame =
            YuvFrame::from_planes(160, 120, luma, chroma.clone(), chroma, Duration::ZERO).unwrap();
        let person = BoundingBox {
            xmin: 60.0,
            ymin: 30.0,
            xmax: 130.0,
            ymax: 110.0,
        };
        (frame, person)
    }

    fn detector(landmarks: Option<[[f32; 2]; 5]>) -> Arc<dyn FaceDetector> {
        Arc::new(StubFaceDetector {
            faces: vec![FaceDetection {
                bbox: BoundingBox {
                    xmin: 10.0,
                    ymin: 10.0,
                    xmax: 50.0,
                    ymax: 55.0,
                },
                confidence: 0.9,
                landmarks,
            }],
        })
    }

    /// The crop embedded is the one enrollment cuts for the same face, so
    /// the two embeddings may be compared.
    #[tokio::test]
    async fn a_live_face_is_embedded_from_its_aligned_crop() {
        let (frame, person) = scene();
        let crop = DynamicImage::ImageRgb8(frame.crop_rgb(rect_of(&person)));
        let aligned = align_face(&crop, &LANDMARKS).unwrap();
        let mut embedder = MockFaceEmbedder::new();
        embedder
            .expect_embed()
            .withf(move |given| *given == aligned)
            .once()
            .returning(|_| Ok(vec![1.0]));
        let mut matcher = MockFaceMatcher::new();
        matcher
            .expect_match_face()
            .once()
            .returning(|_| Ok(FaceVerdict::Stranger));
        let stack = FaceStack {
            detector: detector(Some(LANDMARKS)),
            embedder: Arc::new(embedder),
            matcher: Arc::new(matcher),
            rules: LENIENT,
            memory: None,
        };
        let face = stack.find(&frame, &person).await.unwrap();
        assert_eq!(face.bbox.as_array(), [70.0, 40.0, 110.0, 85.0]);
        let judged = stack.judge(face.usable.unwrap()).await.unwrap();
        assert_eq!(judged, (vec![1.0], FaceVerdict::Stranger));
    }

    /// adr/0074: a face too small, blurred or doubtful, or one that cannot be
    /// aligned, is found all the same, with nothing to recognise it by.
    #[tokio::test]
    async fn a_poor_view_is_found_but_not_usable() {
        let (frame, person) = scene();
        let sharp = sharpness(
            &align_face(
                &DynamicImage::ImageRgb8(frame.crop_rgb(rect_of(&person))),
                &LANDMARKS,
            )
            .unwrap(),
        );
        // The face is 40 by 45 pixels, found with confidence 0.9.
        for (landmarks, rules, usable) in [
            (Some(LANDMARKS), LENIENT, true),
            (None, LENIENT, false),
            (Some([[20.0, 20.0]; 5]), LENIENT, false),
            (
                Some(LANDMARKS),
                FaceRules {
                    min_size: 40.0,
                    ..LENIENT
                },
                true,
            ),
            (
                Some(LANDMARKS),
                FaceRules {
                    min_size: 41.0,
                    ..LENIENT
                },
                false,
            ),
            (
                Some(LANDMARKS),
                FaceRules {
                    min_confidence: 0.95,
                    ..LENIENT
                },
                false,
            ),
            (
                Some(LANDMARKS),
                FaceRules {
                    min_sharpness: sharp,
                    ..LENIENT
                },
                true,
            ),
            (
                Some(LANDMARKS),
                FaceRules {
                    min_sharpness: sharp + 1.0,
                    ..LENIENT
                },
                false,
            ),
        ] {
            let stack = FaceStack {
                detector: detector(landmarks),
                embedder: Arc::new(StubFaceEmbedder::zeros(4)),
                matcher: Arc::new(MockFaceMatcher::new()),
                rules,
                memory: None,
            };
            let face = stack.find(&frame, &person).await.unwrap();
            assert_eq!(face.usable.is_some(), usable, "{landmarks:?} {rules:?}");
        }
    }

    /// Blur lowers sharpness, and a flat image has none.
    #[test]
    fn blur_lowers_sharpness() {
        let checks = DynamicImage::ImageRgb8(image::RgbImage::from_fn(112, 112, |x, y| {
            image::Rgb([if (x / 8 + y / 8) % 2 == 0 { 40 } else { 200 }; 3])
        }));
        let measured = [
            sharpness(&checks),
            sharpness(&checks.blur(1.0)),
            sharpness(&checks.blur(3.0)),
        ];
        assert!(measured.is_sorted_by(|a, b| a > b), "{measured:?}");
        for side in [1, 2, 112] {
            assert_eq!(sharpness(&DynamicImage::new_luma8(side, side)), 0.0);
        }
    }
}
