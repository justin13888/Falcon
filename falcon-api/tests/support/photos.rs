//! Photos to enroll faces from, and an enroller over scripted models.

use std::collections::VecDeque;
use std::sync::Arc;

use falcon_vision::{BoundingBox, FaceDetection, FaceEnroller, MockFaceDetector, StubFaceEmbedder};

/// A 1x1 PNG, as `photos` takes it.
pub const PHOTO: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// An enroller that finds `faces[n]` faces in the nth photo and one in every
/// later photo, each embedded as [`embedding`].
pub fn enroller(faces: &[usize]) -> Arc<FaceEnroller> {
    let mut script: VecDeque<usize> = faces.iter().copied().collect();
    let mut detector = MockFaceDetector::new();
    detector.expect_name().return_const("scripted");
    detector.expect_detect_faces().returning(move |_| {
        let face = FaceDetection {
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 100.0,
                ymax: 100.0,
            },
            confidence: 0.9,
            landmarks: Some([
                [30.0, 40.0],
                [70.0, 40.0],
                [50.0, 60.0],
                [35.0, 80.0],
                [65.0, 80.0],
            ]),
        };
        Ok(vec![face; script.pop_front().unwrap_or(1)])
    });
    let embedder = StubFaceEmbedder {
        embedding: embedding(),
    };
    Arc::new(FaceEnroller::new(Arc::new(detector), Arc::new(embedder)))
}

/// What every face [`enroller`] finds is embedded as.
pub fn embedding() -> Vec<f32> {
    (0..512).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect()
}
