//! Faces on tracked people only (adr/0011-cpu-only-analysis.pkl): the face
//! detector runs on a confirmed `person` track's crop, never the whole
//! frame, so a scene without people costs no face inference at all.

use std::sync::Arc;

use image::DynamicImage;
use tracing::debug;

use super::frame::{PixelRect, YuvFrame};
use crate::detector::BoundingBox;
use crate::face::{FaceDetector, FaceEmbedder, FaceMatch, FaceMatcher};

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
    /// embed it and match it against the gallery. Returns the match and the
    /// face's box in frame coordinates. Failures are logged and count as no
    /// match: the caller retries on a later frame.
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
        let f = rect_of(&face.bbox);
        let face_crop = crop.crop_imm(f.x, f.y, f.width, f.height);
        let matched = match self.embedder.embed(face_crop).await {
            Ok(embedding) => self.matcher.match_face(&embedding).await,
            Err(e) => Err(e),
        };
        match matched {
            Ok(Some(m)) => Some((
                m,
                BoundingBox {
                    xmin: face.bbox.xmin + rect.x as f32,
                    ymin: face.bbox.ymin + rect.y as f32,
                    xmax: face.bbox.xmax + rect.x as f32,
                    ymax: face.bbox.ymax + rect.y as f32,
                },
            )),
            Ok(None) => None,
            Err(e) => {
                debug!(error = %e, "face embedding or matching failed");
                None
            }
        }
    }
}
