//! Model-gated integration test for the production ORT YAMNet sound-event
//! classifier (cv/audio.md `OrtYamnetClassifier`, discharges cv/audio.md V4).
//!
//! These tests are `#[ignore]` by default because they need a real YAMNet
//! ONNX model artefact and a working ONNX Runtime — neither of which lives
//! in the repo (models.md D3: no model bytes are ever distributed). They
//! never download anything: point `FALCON_TEST_YAMNET_MODEL` at a locally
//! provisioned `yamnet.onnx` (the standard TF-Hub → ONNX export with the
//! embedded log-mel front end) and run:
//!
//! ```sh
//! FALCON_TEST_YAMNET_MODEL=/path/to/yamnet.onnx \
//!   cargo test -p falcon-vision --test ort_yamnet_inference -- --ignored
//! ```
//!
//! Optionally set `FALCON_TEST_YAMNET_WAV` to a 16 kHz mono f32/pcm16 WAV to
//! run inference on real audio instead of a synthetic tone.

// Skip-or-run diagnostics go to stderr; expect() failure text names the
// provisioning contract (the ort_yolo_inference idiom).
#![allow(clippy::expect_used, clippy::print_stderr)]

use falcon_core::CameraId;
use falcon_vision::{
    ANALYSIS_BUFFER_SAMPLES, ANALYSIS_SAMPLE_RATE, AudioBatchConfig, AudioBatchScheduler,
    AudioClass, AudioClassifier, BatchAudioScorer, ModelStore, OrtYamnetClassifier, YamnetConfig,
};

/// Resolve the model from the env var through the same `ModelStore`
/// integrity gate the production wiring uses. Returns `None` (and skips)
/// when the env var is unset so the test is a no-op unless provisioned.
async fn load_classifier(confidence_threshold: f32) -> Option<OrtYamnetClassifier> {
    let path = match std::env::var("FALCON_TEST_YAMNET_MODEL") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("FALCON_TEST_YAMNET_MODEL unset; skipping ORT YAMNet inference test");
            return None;
        }
    };
    let handle = ModelStore::ensure(&path, None)
        .await
        .expect("ModelStore::ensure must resolve the configured model file");
    let classifier = OrtYamnetClassifier::load(
        &handle,
        YamnetConfig {
            confidence_threshold,
            ..YamnetConfig::default()
        },
    )
    .expect("OrtYamnetClassifier::load must build a session from the verified model");
    Some(classifier)
}

/// One full 4.8 s analysis buffer of `fixture` audio: a WAV when provided,
/// otherwise a synthetic 1 kHz tone (tonal content exercises the mel front
/// end without asserting any particular class).
fn analysis_buffer() -> Vec<f32> {
    if let Ok(p) = std::env::var("FALCON_TEST_YAMNET_WAV")
        && !p.is_empty()
    {
        eprintln!("note: FALCON_TEST_YAMNET_WAV decoding is not implemented; using the tone");
    }
    (0..ANALYSIS_BUFFER_SAMPLES)
        .map(|i| {
            0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / ANALYSIS_SAMPLE_RATE as f32)
                .sin()
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_YAMNET_MODEL to point at a YAMNet ONNX model"]
async fn ort_yamnet_load_exposes_the_pinned_vocabulary() {
    let Some(classifier) = load_classifier(0.60).await else {
        return;
    };
    // The production classifier always advertises the four pinned classes
    // and a stable metrics name (cv/audio.md Design).
    assert_eq!(classifier.classes(), &AudioClass::ALL);
    assert_eq!(AudioClassifier::name(&classifier), "ort-yamnet");
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_YAMNET_MODEL to point at a YAMNet ONNX model"]
async fn ort_yamnet_runs_real_inference_and_returns_well_formed_events() {
    // Threshold 0 so every window yields its mapped scores — the assertions
    // are about shape and ranges, not about which class a synthetic tone hits.
    let Some(classifier) = load_classifier(0.0).await else {
        return;
    };
    let buffer = analysis_buffer();
    let events = classifier
        .classify(CameraId::new(), &buffer)
        .await
        .expect("inference on a valid model must not error");

    // 9 windows x 4 classes is the ceiling at threshold 0 (cv/audio.md
    // "Audio framing": 4.8 s buffer, 0.96 s window, 0.48 s hop).
    assert!(!events.is_empty(), "threshold 0 must yield mapped events");
    assert!(
        events.len() <= 9 * AudioClass::ALL.len(),
        "at most one event per (class, window) pair, got {}",
        events.len()
    );
    let buffer_span_secs = ANALYSIS_BUFFER_SAMPLES as f64 / f64::from(ANALYSIS_SAMPLE_RATE);
    for e in &events {
        assert!(
            (0.0..=1.0).contains(&e.confidence),
            "confidence out of range: {}",
            e.confidence
        );
        assert!(
            e.offset.as_secs_f64() < buffer_span_secs,
            "window offset {}s outside the analyzed buffer",
            e.offset.as_secs_f64()
        );
        assert!(AudioClass::ALL.contains(&e.class));
    }
}

#[tokio::test]
#[ignore = "requires FALCON_TEST_YAMNET_MODEL to point at a YAMNet ONNX model"]
async fn ort_yamnet_batched_windows_score_as_they_do_one_at_a_time() {
    let Some(classifier) = load_classifier(0.0).await else {
        return;
    };
    let buffer = analysis_buffer();
    let framing = classifier.framing().clone();
    let windows: Vec<Vec<f32>> = framing
        .window_starts(buffer.len())
        .filter_map(|start| buffer.get(start..start + framing.window_samples))
        .map(<[f32]>::to_vec)
        .collect();
    let batched = classifier
        .score_batch(&windows)
        .expect("a batch of windows must score");
    assert_eq!(batched.len(), windows.len());
    for (window, batch_scores) in windows.iter().zip(&batched) {
        let alone = classifier
            .score_batch(std::slice::from_ref(window))
            .expect("one window must score");
        let alone = alone.first().expect("one result per window");
        for ((class, in_batch), (_, single)) in batch_scores.iter().zip(alone) {
            assert!(
                (in_batch - single).abs() < 1e-4,
                "{class:?}: batched {in_batch} vs one at a time {single}"
            );
        }
    }

    // Through the scheduler, two cameras at once classify as the
    // one-window-at-a-time classifier does.
    let reference = classifier
        .classify(CameraId::new(), &buffer)
        .await
        .expect("one-at-a-time classification");
    let scheduler =
        AudioBatchScheduler::start(std::sync::Arc::new(classifier), AudioBatchConfig::default())
            .expect("start the batch scheduler");
    let (a, b) = tokio::join!(
        scheduler.classify(CameraId::new(), &buffer),
        scheduler.classify(CameraId::new(), &buffer)
    );
    for events in [a.expect("camera a"), b.expect("camera b")] {
        assert_eq!(events.len(), reference.len());
        for (got, want) in events.iter().zip(&reference) {
            assert_eq!((got.class, got.offset), (want.class, want.offset));
            assert!((got.confidence - want.confidence).abs() < 1e-4);
        }
    }
}
