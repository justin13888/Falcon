//! Why a fresh Falcon install detects nothing, and how it tells you.
//!
//! ```text
//! cargo run -p falcon-vision --example model_gating
//! ```
//!
//! Falcon ships no ONNX models: YOLOv8's weights are AGPL-3.0 with a
//! separate commercial licence, so redistributing them is not ours to do
//! ([cv/detection.md], [cv/models.md] D3). An operator provisions the files
//! themselves. That makes "detection is silently doing nothing" the single
//! most likely first-run confusion, and this example walks the exact
//! decision the composition root makes.
//!
//! `ModelStore::ensure` has three outcomes, and the difference between them
//! is the whole design:
//!
//! | Outcome | What happens |
//! |---|---|
//! | file present, hash absent or matching | the real ORT detector loads |
//! | **file absent** | an inert stub, and a loud startup warning |
//! | **hash configured and mismatched** | **startup aborts** |
//!
//! The asymmetry is deliberate ([cv/models.md] D2). A missing model is a
//! deployment that has not finished, which should run and complain. A model
//! whose hash does not match is a file that is not what the operator
//! declared, which is a security question -- so it fails closed rather than
//! degrading quietly.

use std::sync::Arc;

use falcon_vision::{CvError, ModelStore, ObjectDetector, StubObjectDetector};
use image::DynamicImage;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;

    // 1. No model file: the path a default install takes.
    let missing = dir.path().join("yolov8n.onnx");
    match ModelStore::ensure(&missing, None).await {
        Err(CvError::ModelNotFound { path }) => {
            println!("no model at {}", path.display());
            println!("  -> falls back to an inert detector, with a startup WARN");
            let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![]));
            let found = detector.detect(DynamicImage::new_rgb8(64, 64)).await?.len();
            println!(
                "  -> detector `{}` returns {found} detections, always",
                detector.name()
            );
        }
        Ok(_) => println!("UNEXPECTED: a nonexistent file resolved"),
        Err(e) => println!("UNEXPECTED: {e}"),
    }

    // 2. A file that exists, with no hash pinned. `ensure` still computes
    //    and reports the SHA-256, so an operator can pin it afterwards
    //    without hunting for the value ([cv/models.md] D1).
    println!();
    let present = dir.path().join("model.onnx");
    std::fs::write(&present, b"not a real onnx model, but a real file")?;
    let handle = ModelStore::ensure(&present, None).await?;
    println!("model present, no hash pinned");
    println!("  -> resolved, {} bytes", handle.size);
    println!("  -> sha256 {} (pin this in your config)", handle.sha256);

    // 3. The same file with a hash that does not match. Fails closed --
    //    startup aborts rather than loading a file that is not what the
    //    operator declared.
    println!();
    let wrong = "0".repeat(64);
    match ModelStore::ensure(&present, Some(&wrong)).await {
        Err(CvError::IntegrityFailed {
            expected, actual, ..
        }) => {
            println!("model present, hash mismatched");
            println!("  expected {expected}");
            println!("  actual   {actual}");
            println!("  -> startup ABORTS; it does not fall back to a stub");
        }
        Ok(_) => println!("UNEXPECTED: a mismatched hash was accepted"),
        Err(e) => println!("UNEXPECTED: {e}"),
    }

    println!("\nA fresh install takes path 1 for every detector it has no model for.");
    println!("The startup log names each one; nothing else in the system will.");
    Ok(())
}
