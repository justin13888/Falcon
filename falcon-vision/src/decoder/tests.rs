#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Arc;

use metrics_util::debugging::{DebugValue, DebuggingRecorder};

use super::*;

/// A 64x64 baseline-profile H.264 IDR access unit (SPS + PPS + SEI + IDR),
/// Annex-B framed. Provenance is checked into
/// `tests/fixtures/keyframe_64x64.h264` (see that dir); generated with
/// ffmpeg `testsrc` so the frame is a coloured pattern, not a flat fill.
const KEYFRAME_64X64: &[u8] = include_bytes!("../../tests/fixtures/keyframe_64x64.h264");

// ---------------------------------------------------------------------------
// OpenH264Decoder (CPU backend)
// ---------------------------------------------------------------------------

#[test]
fn decodes_keyframe_to_expected_dimensions() {
    let image = OpenH264Decoder::decode_blocking(KEYFRAME_64X64).expect("decode keyframe");
    assert_eq!(image.width(), 64);
    assert_eq!(image.height(), 64);
}

#[test]
fn decoded_pixels_are_not_constant() {
    let image = OpenH264Decoder::decode_blocking(KEYFRAME_64X64).expect("decode keyframe");
    let rgb = image.to_rgb8();
    let samples: Vec<f64> = rgb.pixels().flat_map(|p| p.0).map(f64::from).collect();
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    let variance = samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / samples.len() as f64;
    assert!(
        variance > 1.0,
        "decoded frame should carry image detail, got variance {variance}"
    );
}

#[tokio::test]
async fn async_decode_matches_blocking() {
    let decoder = OpenH264Decoder::new();
    assert_eq!(decoder.name(), "openh264");
    let image = decoder.decode(KEYFRAME_64X64).await.expect("async decode");
    assert_eq!((image.width(), image.height()), (64, 64));
}

#[tokio::test]
async fn garbage_input_maps_to_nal_decode_error() {
    let decoder = OpenH264Decoder::new();
    let err = decoder
        .decode(&[0x00, 0x00, 0x00, 0x01, 0xff, 0xde, 0xad, 0xbe, 0xef])
        .await
        .expect_err("garbage NAL should fail");
    assert!(matches!(err, CvError::NalDecode(_)), "got {err:?}");
}

// ---------------------------------------------------------------------------
// Codec capability (cv/pipeline.md "Codec capability", D7) — the declaration
// the scheduler's codec gate consults, unit-tested on both backend kinds.
// ---------------------------------------------------------------------------

/// S63: the CPU backend decodes H.264 only — HEVC is rejected **by design**
/// (D7: no CPU H.265 decode path exists in Falcon).
#[test]
fn openh264_supports_h264_and_rejects_hevc_by_design() {
    let decoder = OpenH264Decoder::new();
    assert!(decoder.supports(KeyframeCodec::H264));
    assert!(!decoder.supports(KeyframeCodec::H265));
}

/// The metrics wrapper must not distort capability: the codec gate sees the
/// same answers through `TimedDecoder` as from the inner backend.
#[test]
fn timed_decoder_delegates_supports() {
    let timed = TimedDecoder::new(Arc::new(OpenH264Decoder::new()));
    assert!(timed.supports(KeyframeCodec::H264));
    assert!(!timed.supports(KeyframeCodec::H265));
}

/// Codec names are the pinned lowercase metric-label values, matching the
/// stream-side `VideoCodec::as_str`.
#[test]
fn keyframe_codec_names_are_stable() {
    assert_eq!(KeyframeCodec::H264.as_str(), "h264");
    assert_eq!(KeyframeCodec::H265.as_str(), "h265");
    assert_eq!(KeyframeCodec::H265.to_string(), "h265");
}

// ---------------------------------------------------------------------------
// Metric emission (core/observability.md catalog rows)
// ---------------------------------------------------------------------------

#[test]
fn decode_seconds_histogram_is_recorded_with_backend_label() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        super::record_decode_seconds("openh264", std::time::Duration::from_millis(7));
    });
    let samples: Vec<_> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _unit, _desc, value)| {
            let (kind, key) = key.into_parts();
            if kind != metrics_util::MetricKind::Histogram
                || key.name() != "falcon_cv_decode_seconds"
            {
                return None;
            }
            let backend = key
                .labels()
                .find(|l| l.key() == "backend")
                .map(|l| l.value().to_owned())?;
            match value {
                DebugValue::Histogram(v) => Some((backend, v)),
                _ => None,
            }
        })
        .collect();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].0, "openh264");
    assert_eq!(samples[0].1.len(), 1);
    assert!((samples[0].1[0].into_inner() - 0.007).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// TimedDecoder delegation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timed_decoder_delegates_name_and_decode() {
    let inner = Arc::new(OpenH264Decoder::new());
    let timed = TimedDecoder::new(inner);
    assert_eq!(timed.name(), "openh264");
    let image = timed.decode(KEYFRAME_64X64).await.expect("decode");
    assert_eq!((image.width(), image.height()), (64, 64));
    let err = timed
        .decode(&[0x00, 0x00, 0x00, 0x01, 0xff])
        .await
        .expect_err("garbage must still fail through the wrapper");
    assert!(matches!(err, CvError::NalDecode(_)));
}
