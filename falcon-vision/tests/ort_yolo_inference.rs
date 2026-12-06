//! Model-gated integration test for the production ORT YOLO object detector
//! (cv/detection.md `OrtYoloDetector`, discharges cv/detection.md V2).
//!
//! These tests are `#[ignore]` by default because they need a real YOLOv8 ONNX
//! model artefact and a working ONNX Runtime — neither of which lives in the
//! repo. They never download anything: point `FALCON_TEST_YOLO_MODEL` at a
//! locally provisioned `yolov8n.onnx` (or equivalent) and run:
//!
//! ```sh
//! FALCON_TEST_YOLO_MODEL=/path/to/yolov8n.onnx \
//!   cargo test -p falcon-vision --test ort_yolo_inference -- --ignored
//! ```
//!
//! Optionally set `FALCON_TEST_YOLO_IMAGE` to a decodable image file to run
//! inference on real pixels instead of a synthetic blank frame.

use falcon_vision::{COCO_CLASSES, ModelStore, ObjectDetector, OrtYoloDetector, YoloConfig};

/// Resolve the model from the env var, going through the same `ModelStore`
/// integrity gate the production wiring uses. Returns `None` (and skips) when
/// the env var is unset so the test is a no-op unless explicitly provisioned.
async fn load_detector() -> Option<OrtYoloDetector> {
    let path = match std::env::var("FALCON_TEST_YOLO_MODEL") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("FALCON_TEST_YOLO_MODEL unset; skipping ORT YOLO inference test");
            return None;
        }
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("ModelStore::ensure must resolve the configured model file");
    let detector = OrtYoloDetector::load(&handle, YoloConfig::default())
        .expect("OrtYoloDetector::load must build a session from the verified model");
    Some(detector)
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_YOLO_MODEL to point at a YOLOv8 ONNX model"]
async fn ort_yolo_load_exposes_full_coco_vocabulary() {
    let Some(detector) = load_detector().await else {
        return;
    };
    // The production detector always advertises the full COCO-80 vocabulary and
    // a stable metrics name (cv/detection.md Design).
    assert_eq!(detector.labels().len(), COCO_CLASSES.len());
    assert_eq!(detector.labels().len(), 80);
    assert_eq!(detector.name(), "ort-yolo");
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_YOLO_MODEL to point at a YOLOv8 ONNX model"]
async fn ort_yolo_runs_real_inference_and_returns_well_formed_detections() {
    let Some(detector) = load_detector().await else {
        return;
    };

    // Fixture: a real image when provided, otherwise a synthetic blank RGB frame
    // of non-square dimensions to exercise letterbox + un-letterbox geometry.
    let (image, src_w, src_h) = match std::env::var("FALCON_TEST_YOLO_IMAGE") {
        Ok(p) if !p.is_empty() => {
            let img = image::open(&p).expect("FALCON_TEST_YOLO_IMAGE must be a decodable image");
            let (w, h) = (img.width(), img.height());
            (img, w, h)
        }
        _ => (image::DynamicImage::new_rgb8(640, 480), 640, 480),
    };

    let detections = detector
        .detect(image)
        .await
        .expect("inference on a valid model must not error");

    // Shape assertions: bounded count, valid geometry, valid confidence, and a
    // label drawn from the COCO vocabulary — the contract every consumer relies
    // on (cv/detection.md Design, postprocessing).
    assert!(
        detections.len() <= YoloConfig::default().max_detections,
        "detections must be capped at max_detections, got {}",
        detections.len()
    );
    for d in &detections {
        assert!(
            (0.0..=1.0).contains(&d.confidence),
            "confidence out of range: {}",
            d.confidence
        );
        assert!(d.bbox.xmin <= d.bbox.xmax, "bbox x invariant violated");
        assert!(d.bbox.ymin <= d.bbox.ymax, "bbox y invariant violated");
        // Boxes are clamped into source-image pixel coordinates.
        assert!(d.bbox.xmin >= 0.0 && d.bbox.xmax <= src_w as f32);
        assert!(d.bbox.ymin >= 0.0 && d.bbox.ymax <= src_h as f32);
        assert!(
            COCO_CLASSES.contains(&d.label.as_str()),
            "unexpected label outside COCO vocabulary: {}",
            d.label
        );
    }
}

/// A batch is the same as its items one at a time, on the CPU provider with
/// a multi-threaded pool (adr/0012): batching changes cost, never results.
#[tokio::test]
#[ignore = "requires FALCON_TEST_YOLO_MODEL to point at a YOLO ONNX model"]
async fn ort_yolo_batches_match_single_runs() {
    use falcon_core::ExecutionProvider;
    use falcon_vision::{BatchDetector, SessionTuning};

    let Ok(path) = std::env::var("FALCON_TEST_YOLO_MODEL") else {
        return;
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("model resolves");
    let detector = OrtYoloDetector::load_tuned(
        &handle,
        YoloConfig::default(),
        &SessionTuning {
            provider: ExecutionProvider::Cpu,
            openvino_device: "AUTO".into(),
            intra_threads: 3,
        },
    )
    .expect("tuned session builds");
    let crops: Vec<image::RgbImage> = (0..3u8)
        .map(|i| {
            image::RgbImage::from_fn(200 + u32::from(i) * 40, 180, |x, y| {
                image::Rgb([(x % 255) as u8, (y % 255) as u8, i * 60])
            })
        })
        .collect();
    let batched = detector.detect_batch(&crops).expect("batch runs");
    assert_eq!(batched.len(), crops.len());
    for (crop, expected) in crops.iter().zip(&batched) {
        let single = detector
            .detect_batch(std::slice::from_ref(crop))
            .expect("single runs");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].len(), expected.len());
        for (a, b) in single[0].iter().zip(expected) {
            assert_eq!(a.label, b.label);
            assert!((a.confidence - b.confidence).abs() < 1e-3);
        }
    }
}
