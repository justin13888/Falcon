//! Model-gated integration test for the production ORT face stack:
//! `OrtRetinaFaceDetector` + `OrtArcFaceEmbedder` (cv/face.md
//! `OrtRetinaFaceDetector` / `OrtArcFaceEmbedder`, discharges cv/face.md V1+V2
//! and server/wiring.md V7).
//!
//! These tests are `#[ignore]` by default because they need real RetinaFace and
//! ArcFace ONNX model artefacts and a working ONNX Runtime — none of which live
//! in the repo. They never download anything: point the env vars at locally
//! provisioned models and run:
//!
//! ```sh
//! FALCON_TEST_RETINAFACE_MODEL=/path/to/retinaface.onnx \
//! FALCON_TEST_ARCFACE_MODEL=/path/to/arcface.onnx \
//! FALCON_TEST_FACE_IMAGE=/path/to/face.jpg \
//!   cargo test -p falcon-vision --test ort_retinaface_arcface -- --ignored
//! ```
//!
//! `FALCON_TEST_FACE_IMAGE` (a decodable image containing at least one face)
//! is required for the end-to-end detect→embed→match test; the load/shape
//! tests run on a synthetic frame.

#![allow(clippy::expect_used, clippy::print_stderr)]

use falcon_vision::{
    ArcFaceConfig, FaceDetector, FaceEmbedder, ModelStore, OrtArcFaceEmbedder,
    OrtRetinaFaceDetector, RetinaFaceConfig, cosine_similarity,
};

/// Load the RetinaFace detector via the same `ModelStore` integrity gate the
/// production wiring uses. Returns `None` (skip) when the env var is unset.
async fn load_detector() -> Option<OrtRetinaFaceDetector> {
    let path = match std::env::var("FALCON_TEST_RETINAFACE_MODEL") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("FALCON_TEST_RETINAFACE_MODEL unset; skipping ORT RetinaFace test");
            return None;
        }
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("ModelStore::ensure must resolve the configured RetinaFace model");
    let detector = OrtRetinaFaceDetector::load(&handle, RetinaFaceConfig::default())
        .expect("OrtRetinaFaceDetector::load must build a session from the verified model");
    Some(detector)
}

/// Load the ArcFace embedder through `ModelStore`. Returns `None` (skip) when
/// the env var is unset.
async fn load_embedder() -> Option<OrtArcFaceEmbedder> {
    let path = match std::env::var("FALCON_TEST_ARCFACE_MODEL") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("FALCON_TEST_ARCFACE_MODEL unset; skipping ORT ArcFace test");
            return None;
        }
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("ModelStore::ensure must resolve the configured ArcFace model");
    let embedder = OrtArcFaceEmbedder::load(&handle, ArcFaceConfig::default())
        .expect("OrtArcFaceEmbedder::load must build a session from the verified model");
    Some(embedder)
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_RETINAFACE_MODEL to point at a RetinaFace ONNX model"]
async fn retinaface_detects_faces_with_well_formed_geometry_and_landmarks() {
    let Some(detector) = load_detector().await else {
        return;
    };
    assert_eq!(detector.name(), "ort-retinaface");

    // Prefer a real face image; fall back to a synthetic frame (which should
    // simply yield zero detections without erroring).
    let (image, src_w, src_h) = match std::env::var("FALCON_TEST_FACE_IMAGE") {
        Ok(p) if !p.is_empty() => {
            let img = image::open(&p).expect("FALCON_TEST_FACE_IMAGE must be a decodable image");
            let (w, h) = (img.width(), img.height());
            (img, w, h)
        }
        _ => (image::DynamicImage::new_rgb8(640, 480), 640, 480),
    };

    let faces = detector
        .detect_faces(image)
        .await
        .expect("inference on a valid model must not error");

    for f in &faces {
        assert!(
            (0.0..=1.0).contains(&f.confidence),
            "confidence out of range: {}",
            f.confidence
        );
        assert!(f.bbox.xmin <= f.bbox.xmax, "bbox x invariant violated");
        assert!(f.bbox.ymin <= f.bbox.ymax, "bbox y invariant violated");
        assert!(f.bbox.xmin >= 0.0 && f.bbox.xmax <= src_w as f32);
        assert!(f.bbox.ymin >= 0.0 && f.bbox.ymax <= src_h as f32);
        // The RetinaFace head always populates 5 landmarks, in source px.
        let pts = f
            .landmarks
            .expect("RetinaFace must populate 5-point landmarks");
        for [px, py] in pts {
            assert!(px >= 0.0 && px <= src_w as f32, "landmark x oob: {px}");
            assert!(py >= 0.0 && py <= src_h as f32, "landmark y oob: {py}");
        }
    }
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_ARCFACE_MODEL to point at an ArcFace ONNX model"]
async fn arcface_embeds_to_normalized_512d_vector() {
    let Some(embedder) = load_embedder().await else {
        return;
    };
    assert_eq!(embedder.name(), "ort-arcface");
    assert_eq!(embedder.dimension(), 512);

    let crop = image::DynamicImage::new_rgb8(112, 112);
    let emb = embedder
        .embed(crop)
        .await
        .expect("embedding a valid crop must not error");
    assert_eq!(emb.len(), 512, "ArcFace must emit a 512-d embedding");
    // L2-normalized: unit length (a zero crop may degenerate; allow that).
    let norm = emb.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!(
        norm == 0.0 || (norm - 1.0).abs() < 1e-3,
        "embedding must be L2-normalized or zero, got |v| = {norm}"
    );
}

/// End-to-end: detect a face in a known image, embed it, enroll that
/// embedding, and assert a **perturbed** re-capture of the same face still
/// matches above the default threshold (0.55) — while a non-face crop scores
/// strictly lower. Embedding the identical crop twice is a cos = 1.0
/// tautology that passes under any preprocessing bug; the perturbations
/// (brightness step + a small crop shift, camera-style variation) make the
/// invariance claim real, and the negative probe makes the threshold
/// meaningful. Exercises the full RetinaFace → crop → ArcFace → cosine path.
#[tokio::test]
#[ignore = "requires RETINAFACE + ARCFACE models and FALCON_TEST_FACE_IMAGE"]
async fn enrolled_face_matches_itself_above_threshold() {
    let (Some(detector), Some(embedder)) = (load_detector().await, load_embedder().await) else {
        return;
    };
    let img_path = match std::env::var("FALCON_TEST_FACE_IMAGE") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("FALCON_TEST_FACE_IMAGE unset; skipping end-to-end face match test");
            return;
        }
    };
    let image = image::open(&img_path).expect("FALCON_TEST_FACE_IMAGE must be a decodable image");

    let faces = detector.detect_faces(image.clone()).await.expect("detect");
    let face = faces
        .into_iter()
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
        .expect("the reference image must contain at least one detectable face");

    // Crop to the detected bbox (clamped) — the same plain crop the scheduler
    // feeds the embedder until landmark alignment (cv/face.md D4) lands.
    let (w, h) = (image.width() as f32, image.height() as f32);
    let x0 = face.bbox.xmin.clamp(0.0, w - 1.0).round() as u32;
    let y0 = face.bbox.ymin.clamp(0.0, h - 1.0).round() as u32;
    let x1 = face.bbox.xmax.clamp(0.0, w).round() as u32;
    let y1 = face.bbox.ymax.clamp(0.0, h).round() as u32;
    let (cw, ch) = (x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1));
    let crop = image.crop_imm(x0, y0, cw, ch);

    // Enroll the clean crop once.
    let enrolled = embedder.embed(crop.clone()).await.expect("embed enroll");

    // Probe 1: the same face, perturbed — brightened and re-cropped with a
    // small (~4% of the box) offset, as a second capture would be.
    let dx = (cw / 25).max(2);
    let dy = (ch / 25).max(2);
    let shifted = image.crop_imm(x0.saturating_add(dx), y0.saturating_add(dy), cw, ch);
    let perturbed = shifted.brighten(12);
    let probe = embedder.embed(perturbed).await.expect("embed probe");
    let sim = cosine_similarity(&enrolled, &probe);
    assert!(
        sim >= 0.55,
        "a perturbed re-capture of the enrolled face must still clear the \
         0.55 threshold, got {sim}"
    );

    // Probe 2 (negative): a deterministic noise crop of the same size must
    // score strictly below the genuine probe — if preprocessing collapsed
    // every input to the same tensor, this catches it.
    let mut noise = image::RgbImage::new(cw, ch);
    for (x, y, px) in noise.enumerate_pixels_mut() {
        // Cheap deterministic pseudo-noise; no RNG dependency.
        let v = (x
            .wrapping_mul(31)
            .wrapping_add(y.wrapping_mul(17))
            .wrapping_mul(2654435761)
            >> 24) as u8;
        *px = image::Rgb([v, v.wrapping_mul(3), v.wrapping_mul(7)]);
    }
    let negative = embedder
        .embed(image::DynamicImage::ImageRgb8(noise))
        .await
        .expect("embed negative");
    let neg_sim = cosine_similarity(&enrolled, &negative);
    assert!(
        neg_sim < sim,
        "a noise crop must be less similar to the enrollment ({neg_sim}) \
         than the genuine perturbed probe ({sim})"
    );
    assert!(
        neg_sim < 0.55,
        "a noise crop must not clear the match threshold, got {neg_sim}"
    );
}
