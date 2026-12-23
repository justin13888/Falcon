//! Faces on tracked people only (adr/0011-cpu-only-analysis.pkl): the face
//! detector runs on a confirmed `person` track's crop, never the whole
//! frame, so a scene without people costs no face inference at all.

use std::sync::Arc;

use image::DynamicImage;
use tracing::debug;

use super::frame::{PixelRect, YuvFrame};
use crate::detector::BoundingBox;
use crate::face::{FaceDetector, FaceEmbedder, FaceMatch, FaceMatcher, FaceVerdict};
use crate::face_align::align_face;

/// The face stack run on tracked people.
#[derive(Clone)]
pub struct FaceStack {
    pub detector: Arc<dyn FaceDetector>,
    pub embedder: Arc<dyn FaceEmbedder>,
    pub matcher: Arc<dyn FaceMatcher>,
}

impl std::fmt::Debug for FaceStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaceStack")
            .field("detector", &self.detector.name())
            .field("embedder", &self.embedder.name())
            .finish_non_exhaustive()
    }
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
    /// Detect the most confident face inside `person` (a box in `frame`),
    /// align and embed it, and match it against the gallery. Returns the
    /// match and the face's box in frame coordinates. Failures, a face that
    /// cannot be aligned among them, are logged and count as no match: the
    /// caller retries on a later frame.
    pub(crate) async fn match_person(
        &self,
        frame: &YuvFrame,
        person: &BoundingBox,
    ) -> Option<(FaceMatch, BoundingBox)> {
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
        let Some(aligned) = face.landmarks.and_then(|l| align_face(&crop, &l)) else {
            debug!("a face has no landmarks to align it by; not matched");
            return None;
        };
        let matched = match self.embedder.embed(aligned).await {
            Ok(embedding) => self.matcher.match_face(&embedding).await,
            Err(e) => Err(e),
        };
        match matched {
            Ok(FaceVerdict::Match(m)) => Some((
                m,
                BoundingBox {
                    xmin: face.bbox.xmin + rect.x as f32,
                    ymin: face.bbox.ymin + rect.y as f32,
                    xmax: face.bbox.xmax + rect.x as f32,
                    ymax: face.bbox.ymax + rect.y as f32,
                },
            )),
            Ok(_) => None,
            Err(e) => {
                debug!(error = %e, "face embedding or matching failed");
                None
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::face::{
        FaceDetection, MockFaceEmbedder, MockFaceMatcher, StubFaceDetector, StubFaceEmbedder,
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
        matcher.expect_match_face().once().returning(|_| {
            Ok(FaceVerdict::Match(FaceMatch {
                identity_id: falcon_core::FaceIdentityId::new(),
                enrollment_id: falcon_core::FaceEnrollmentId::new(),
                similarity: 0.9,
            }))
        });
        let stack = FaceStack {
            detector: detector(Some(LANDMARKS)),
            embedder: Arc::new(embedder),
            matcher: Arc::new(matcher),
        };
        let (_, bbox) = stack.match_person(&frame, &person).await.unwrap();
        assert_eq!(bbox.as_array(), [70.0, 40.0, 110.0, 85.0]);
    }

    /// The gallery holds aligned embeddings only: a face that cannot be
    /// aligned is not compared with it.
    #[tokio::test]
    async fn a_face_without_landmarks_is_never_matched() {
        let (frame, person) = scene();
        let mut matcher = MockFaceMatcher::new();
        matcher.expect_match_face().never();
        let stack = FaceStack {
            detector: detector(None),
            embedder: Arc::new(StubFaceEmbedder::one_hot(4, 0)),
            matcher: Arc::new(matcher),
        };
        assert!(stack.match_person(&frame, &person).await.is_none());
    }
}
