#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use falcon_core::DecodeBackend;
use image::DynamicImage;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

use super::backend::{
    DECODE_BACKEND_LABELS, DecodeBackendError, record_backend_active, select_decode_backend,
};
use super::nvdec::{
    NvdecDecoder, NvdecEngine, NvdecProbe, NvdecProbeError, NvdecProbeStage, RuntimeNvdecProbe,
};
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

/// S63: NVDEC declares HEVC on the engine seam, so the GPU HEVC-analysis
/// path lights up the moment the V4 session engine lands — no scheduler
/// change needed.
#[test]
fn nvdec_declares_h264_and_hevc_capability() {
    let decoder = NvdecDecoder::new(Arc::new(FixedEngine));
    assert!(decoder.supports(KeyframeCodec::H264));
    assert!(decoder.supports(KeyframeCodec::H265));
}

/// The metrics wrapper must not distort capability: the codec gate sees the
/// same answers through `TimedDecoder` as from the inner backend.
#[test]
fn timed_decoder_delegates_supports() {
    let timed = TimedDecoder::new(Arc::new(OpenH264Decoder::new()));
    assert!(timed.supports(KeyframeCodec::H264));
    assert!(!timed.supports(KeyframeCodec::H265));
    let timed_nvdec = TimedDecoder::new(Arc::new(NvdecDecoder::new(Arc::new(FixedEngine))));
    assert!(timed_nvdec.supports(KeyframeCodec::H265));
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
// Test doubles for the selection matrix
// ---------------------------------------------------------------------------

/// Inert NVDEC engine standing in for a probed GPU session.
struct FixedEngine;

impl NvdecEngine for FixedEngine {
    fn decode_keyframe(&self, _keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        Ok(DynamicImage::new_rgb8(64, 64))
    }
    fn describe(&self) -> String {
        "fixed test engine".to_owned()
    }
}

/// Failing NVDEC engine, for the backend-agnostic error contract.
struct FailingEngine;

impl NvdecEngine for FailingEngine {
    fn decode_keyframe(&self, _keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        Err(CvError::NalDecode("nvdec session rejected access unit"))
    }
    fn describe(&self) -> String {
        "failing test engine".to_owned()
    }
}

/// Probe double that counts invocations — `cpu` must never probe.
struct CountingProbe {
    calls: AtomicUsize,
    outcome: Result<(), NvdecProbeError>,
}

impl CountingProbe {
    fn ok() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcome: Ok(()),
        }
    }
    fn failing(stage: NvdecProbeStage, reason: &str) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcome: Err(NvdecProbeError::new(stage, reason)),
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NvdecProbe for CountingProbe {
    fn probe(&self) -> Result<Arc<dyn NvdecEngine>, NvdecProbeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.outcome {
            Ok(()) => Ok(Arc::new(FixedEngine)),
            Err(e) => Err(e.clone()),
        }
    }
}

// ---------------------------------------------------------------------------
// Selection matrix: auto / nvdec / cpu × probe ok / fail
// (cv/pipeline.md "Backend selection" behaviour table)
// ---------------------------------------------------------------------------

#[test]
fn cpu_selects_openh264_and_never_probes() {
    let probe = CountingProbe::ok();
    let selection = select_decode_backend(DecodeBackend::Cpu, &probe).expect("cpu never fails");
    assert_eq!(selection.backend, "openh264");
    assert_eq!(selection.decoder.name(), "openh264");
    assert!(selection.fallback_reason.is_none());
    assert_eq!(probe.calls(), 0, "cpu must not run the probe");
}

#[test]
fn auto_with_successful_probe_selects_nvdec() {
    let probe = CountingProbe::ok();
    let selection = select_decode_backend(DecodeBackend::Auto, &probe).expect("auto never fails");
    assert_eq!(selection.backend, "nvdec");
    assert_eq!(selection.decoder.name(), "nvdec");
    assert!(
        selection.fallback_reason.is_none(),
        "a successful probe is not a fallback"
    );
    assert_eq!(probe.calls(), 1);
}

#[test]
fn auto_with_failed_probe_falls_back_to_cpu_with_reason() {
    let probe = CountingProbe::failing(NvdecProbeStage::KernelDriver, "no NVIDIA kernel driver");
    let selection = select_decode_backend(DecodeBackend::Auto, &probe).expect("auto never fails");
    assert_eq!(selection.backend, "openh264");
    assert_eq!(selection.decoder.name(), "openh264");
    let reason = selection
        .fallback_reason
        .expect("fallback must carry the probe reason");
    assert!(reason.contains("no NVIDIA kernel driver"), "{reason}");
    assert!(reason.contains("kernel-driver"), "{reason}");
}

#[test]
fn nvdec_with_successful_probe_selects_nvdec() {
    let probe = CountingProbe::ok();
    let selection =
        select_decode_backend(DecodeBackend::Nvdec, &probe).expect("probe ok must succeed");
    assert_eq!(selection.backend, "nvdec");
    assert!(selection.fallback_reason.is_none());
}

/// `nvdec` explicitly requested with no device is a startup failure, never a
/// silent fallback (cv/pipeline.md D6, T4).
#[test]
fn nvdec_with_failed_probe_is_an_error_not_a_fallback() {
    let probe = CountingProbe::failing(NvdecProbeStage::Device, "cuInit returned no device");
    let err = select_decode_backend(DecodeBackend::Nvdec, &probe)
        .expect_err("explicit nvdec must abort on probe failure");
    let DecodeBackendError::NvdecUnavailable { probe: probe_err } = &err;
    assert_eq!(probe_err.stage, NvdecProbeStage::Device);
    let msg = err.to_string();
    assert!(msg.contains("cuInit returned no device"), "{msg}");
    assert!(msg.contains("never falls back"), "{msg}");
    assert!(msg.contains("decode.backend"), "{msg}");
}

// ---------------------------------------------------------------------------
// Metric emission (core/observability.md catalog rows)
// ---------------------------------------------------------------------------

/// Read all `falcon_cv_decode_backend_active` gauge values out of a
/// debugging-recorder snapshot, keyed by the `backend` label.
fn backend_gauge_values(snapshotter: &metrics_util::debugging::Snapshotter) -> Vec<(String, f64)> {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _unit, _desc, value)| {
            let (kind, key) = key.into_parts();
            if kind != metrics_util::MetricKind::Gauge
                || key.name() != "falcon_cv_decode_backend_active"
            {
                return None;
            }
            let backend = key
                .labels()
                .find(|l| l.key() == "backend")
                .map(|l| l.value().to_owned())?;
            match value {
                DebugValue::Gauge(v) => Some((backend, v.into_inner())),
                _ => None,
            }
        })
        .collect()
}

#[test]
fn backend_active_gauge_sets_one_for_selected_and_zero_for_others() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        record_backend_active("openh264");
    });
    let mut values = backend_gauge_values(&snapshotter);
    values.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        values,
        vec![("nvdec".to_owned(), 0.0), ("openh264".to_owned(), 1.0)]
    );
}

#[test]
fn backend_active_gauge_covers_every_known_backend_on_selection() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        let probe = CountingProbe::ok();
        let selection = select_decode_backend(DecodeBackend::Auto, &probe).unwrap();
        assert_eq!(selection.backend, "nvdec");
    });
    let mut values = backend_gauge_values(&snapshotter);
    values.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(values.len(), DECODE_BACKEND_LABELS.len());
    assert_eq!(
        values,
        vec![("nvdec".to_owned(), 1.0), ("openh264".to_owned(), 0.0)]
    );
}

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

// ---------------------------------------------------------------------------
// NvdecDecoder plumbing (engine-backed; the real engine needs GPU hardware)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nvdec_decoder_decodes_through_its_engine() {
    let decoder = NvdecDecoder::new(Arc::new(FixedEngine));
    assert_eq!(decoder.name(), "nvdec");
    assert_eq!(decoder.describe(), "fixed test engine");
    let image = decoder.decode(KEYFRAME_64X64).await.expect("engine decode");
    assert_eq!((image.width(), image.height()), (64, 64));
}

/// NVDEC failures surface as `CvError::NalDecode`, identically to the CPU
/// backend, so the per-camera decode-failure degradation stays
/// backend-agnostic (cv/pipeline.md `NvdecDecoder`).
#[tokio::test]
async fn nvdec_decoder_failures_match_cpu_error_taxonomy() {
    let decoder = NvdecDecoder::new(Arc::new(FailingEngine));
    let err = decoder
        .decode(KEYFRAME_64X64)
        .await
        .expect_err("failing engine must error");
    assert!(matches!(err, CvError::NalDecode(_)), "got {err:?}");
}

// ---------------------------------------------------------------------------
// RuntimeNvdecProbe stages (unit-testable half; the driver-touching stages
// need GPU hardware and are exercised only on a CUDA host)
// ---------------------------------------------------------------------------

/// Default (CPU-only) builds report the `build` stage: NVDEC support is not
/// compiled in, and the reason names the CUDA image and the `cpu` escape
/// hatch.
#[cfg(not(feature = "nvdec"))]
#[test]
fn probe_without_nvdec_feature_reports_build_stage() {
    let Err(err) = RuntimeNvdecProbe::default().probe() else {
        panic!("no NVDEC in a default build");
    };
    assert_eq!(err.stage, NvdecProbeStage::Build);
    assert!(err.reason.contains("-cuda"), "{}", err.reason);
    assert!(err.reason.contains("decode.backend"), "{}", err.reason);
}

#[test]
fn host_prerequisites_fail_without_kernel_driver() {
    let dir = tempfile::tempdir().unwrap();
    let probe = RuntimeNvdecProbe::with_paths(
        dir.path().join("does-not-exist/version"),
        vec![dir.path().to_path_buf()],
    );
    let err = probe.check_host_prerequisites().unwrap_err();
    assert_eq!(err.stage, NvdecProbeStage::KernelDriver);
    assert!(
        err.reason.contains("NVIDIA kernel driver"),
        "{}",
        err.reason
    );
}

#[test]
fn host_prerequisites_fail_when_libcuda_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let proc_file = dir.path().join("version");
    std::fs::write(&proc_file, "NVRM version: test").unwrap();
    let probe = RuntimeNvdecProbe::with_paths(&proc_file, vec![dir.path().join("libs")]);
    let err = probe.check_host_prerequisites().unwrap_err();
    assert_eq!(err.stage, NvdecProbeStage::DriverLibrary);
    assert!(err.reason.contains("libcuda"), "{}", err.reason);
}

#[test]
fn host_prerequisites_pass_with_driver_and_versioned_libcuda() {
    let dir = tempfile::tempdir().unwrap();
    let proc_file = dir.path().join("version");
    std::fs::write(&proc_file, "NVRM version: test").unwrap();
    let libdir = dir.path().join("libs");
    std::fs::create_dir(&libdir).unwrap();
    std::fs::write(libdir.join("libcuda.so.1"), b"").unwrap();
    let probe = RuntimeNvdecProbe::with_paths(&proc_file, vec![libdir.clone()]);
    let found = probe.check_host_prerequisites().expect("prerequisites met");
    assert_eq!(found, libdir.join("libcuda.so.1"));
}

/// The probe error's `Display` is the operator-facing fallback reason; it
/// must name the failing stage.
#[test]
fn probe_error_display_names_the_stage() {
    let err = NvdecProbeError::new(NvdecProbeStage::Session, "no session engine");
    let msg = err.to_string();
    assert!(msg.contains("session"), "{msg}");
    assert!(msg.contains("no session engine"), "{msg}");
}
