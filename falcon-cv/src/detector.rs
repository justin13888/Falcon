//! Object detector trait + the `Detection` type.

use async_trait::async_trait;
use image::DynamicImage;

use crate::error::CvError;

/// Axis-aligned bounding box in source-image coordinates (origin top-left,
/// pixels). `xmin <= xmax`, `ymin <= ymax`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingBox {
    pub xmin: f32,
    pub ymin: f32,
    pub xmax: f32,
    pub ymax: f32,
}

impl BoundingBox {
    #[must_use]
    pub fn as_array(&self) -> [f32; 4] {
        [self.xmin, self.ymin, self.xmax, self.ymax]
    }

    #[must_use]
    pub fn area(&self) -> f32 {
        ((self.xmax - self.xmin).max(0.0)) * ((self.ymax - self.ymin).max(0.0))
    }

    /// Intersection-over-Union with `other`. Returns 0.0 if either box is empty.
    #[must_use]
    pub fn iou(&self, other: &Self) -> f32 {
        let xa = self.xmin.max(other.xmin);
        let ya = self.ymin.max(other.ymin);
        let xb = self.xmax.min(other.xmax);
        let yb = self.ymax.min(other.ymax);
        let inter = ((xb - xa).max(0.0)) * ((yb - ya).max(0.0));
        let union = self.area() + other.area() - inter;
        if union <= 0.0 {
            0.0
        } else {
            inter / union
        }
    }
}

/// One detection produced by [`ObjectDetector::detect`].
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub label: String,
    pub confidence: f32,
    pub bbox: BoundingBox,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ObjectDetector: Send + Sync + 'static {
    /// Run inference on `image`. Returns detections with confidence above
    /// the implementation's threshold.
    async fn detect(&self, image: DynamicImage) -> Result<Vec<Detection>, CvError>;

    /// Stable label list this detector might output. Useful for the
    /// GraphQL `availableLabels` query.
    fn labels(&self) -> &[&'static str];

    /// Stable name used in metrics labels.
    fn name(&self) -> &'static str;
}

// ---------------------------------------------------------------------------
// Stub detector for tests.
// ---------------------------------------------------------------------------

/// Returns a fixed list of detections. The `image` argument is ignored.
#[derive(Debug, Clone)]
pub struct StubObjectDetector {
    pub detections: Vec<Detection>,
}

impl StubObjectDetector {
    #[must_use]
    pub fn new(detections: Vec<Detection>) -> Self {
        Self { detections }
    }
}

#[async_trait]
impl ObjectDetector for StubObjectDetector {
    async fn detect(&self, _image: DynamicImage) -> Result<Vec<Detection>, CvError> {
        Ok(self.detections.clone())
    }
    fn labels(&self) -> &[&'static str] {
        &["person", "car", "dog"]
    }
    fn name(&self) -> &'static str {
        "stub"
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn iou_overlapping_boxes() {
        let a = BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 2.0,
            ymax: 2.0,
        };
        let b = BoundingBox {
            xmin: 1.0,
            ymin: 1.0,
            xmax: 3.0,
            ymax: 3.0,
        };
        // Intersection = 1, union = 4+4-1 = 7
        assert!((a.iou(&b) - 1.0 / 7.0).abs() < 1e-6);
    }

    #[test]
    fn iou_disjoint_boxes() {
        let a = BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 1.0,
            ymax: 1.0,
        };
        let b = BoundingBox {
            xmin: 2.0,
            ymin: 2.0,
            xmax: 3.0,
            ymax: 3.0,
        };
        assert_eq!(a.iou(&b), 0.0);
    }

    #[tokio::test]
    async fn stub_detector_returns_canned_detections() {
        let d = StubObjectDetector::new(vec![Detection {
            label: "person".into(),
            confidence: 0.9,
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 1.0,
                ymax: 1.0,
            },
        }]);
        let img = image::DynamicImage::new_rgb8(8, 8);
        let result = d.detect(img).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].label, "person");
    }
}
