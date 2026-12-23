//! Model-gated integration test for the SCRFD face detector (adr/0055).
//!
//! Ignored by default: it needs the pinned `scrfd-500m.onnx` and a working
//! ONNX Runtime, neither of which lives in the repository. It never
//! downloads anything; fetch the model first and point the variable at it:
//!
//! ```sh
//! falcon models fetch --dir target/models --model scrfd-500m
//! FALCON_TEST_SCRFD_MODEL=target/models/scrfd-500m.onnx \
//!   cargo test -p falcon-vision --test ort_scrfd -- --ignored
//! ```

#![allow(clippy::expect_used, clippy::print_stderr)]

use falcon_core::ExecutionProvider;
use falcon_vision::{FaceDetectorFamily, ModelStore, SessionTuning, load_face_detector};
use image::DynamicImage;

#[tokio::test]
#[ignore = "needs FALCON_TEST_SCRFD_MODEL and an ONNX Runtime"]
async fn the_pinned_scrfd_model_selects_the_scrfd_decoder_and_runs() {
    let Ok(path) = std::env::var("FALCON_TEST_SCRFD_MODEL") else {
        eprintln!("FALCON_TEST_SCRFD_MODEL unset; skipping");
        return;
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("the model resolves");
    let tuning = SessionTuning {
        provider: ExecutionProvider::Cpu,
        intra_threads: 2,
        ..SessionTuning::default()
    };
    let (detector, family) = load_face_detector(&handle, 0.5, &tuning)
        .expect("the session builds from the pinned model");
    assert_eq!(family, FaceDetectorFamily::Scrfd);
    assert_eq!(detector.name(), "ort-scrfd");
    // A flat grey frame holds no face; the point is that every stride's
    // heads are found at the configured input side and decode cleanly.
    let faces = detector
        .detect_faces(DynamicImage::new_rgb8(320, 240))
        .await
        .expect("inference and decode succeed");
    assert!(faces.is_empty(), "no face in a blank frame: {faces:?}");
}
