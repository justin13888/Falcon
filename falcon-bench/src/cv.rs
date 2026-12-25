//! Detection throughput and latency, with a real model.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use super::Args;
use super::scrape::{histogram_percentiles, metric_sum};
use super::server::Server;

/// Environment variable that gates the model-dependent `cv` scenario (A2):
/// it must point at a real ONNX file, else `cv` is skipped and reported so.
pub(super) const YOLO_MODEL_ENV: &str = "FALCON_BENCH_YOLO_MODEL";

/// Model-gated CV throughput scenario (A2). Drives the release binary with
/// detection enabled against the ONNX model in `FALCON_BENCH_YOLO_MODEL`, then
/// reads Falcon's own `falcon_cv_*` counters over the recording window. If the
/// env var is unset or does not point at a file the scenario is **skipped** and
/// reported as such — no server is spawned and the harness still exits 0. Per
/// D3 the harness stays a thin driver: throughput/latency numbers come straight
/// from Falcon's Prometheus histograms.
pub(super) async fn cv(args: &Args, data_dir: &Path) -> serde_json::Value {
    let model = match resolve_yolo_model(std::env::var_os(YOLO_MODEL_ENV)) {
        Ok(path) => path,
        Err(reason) => {
            eprintln!("cv: SKIPPED — {reason}");
            return cv_skipped(&reason);
        }
    };

    let dir = data_dir.join("cv");
    std::fs::create_dir_all(&dir).expect("cv dir");
    let mut server = Server::spawn(args, &dir, args.cameras, Some(&model));
    let ready = server.wait_ready().await;
    eprintln!(
        "cv: {} cameras @ {} fps for {}s, model {} (ready in {:.2}s)…",
        args.cameras,
        args.fps,
        args.duration,
        model.display(),
        ready.as_secs_f64()
    );

    let cpu_start = server.cpu_ticks();
    let wall = Instant::now();
    tokio::time::sleep(Duration::from_secs(args.duration)).await;
    let elapsed = wall.elapsed().as_secs_f64();
    let cpu_ticks = server.cpu_ticks().saturating_sub(cpu_start);

    let metrics = server.scrape_metrics().await;
    let peak_rss = server.peak_rss_bytes();
    server.sigterm();
    server.wait_exit();

    let keyframes = metric_sum(&metrics, "falcon_cv_keyframes_processed_total");
    let detections = metric_sum(&metrics, "falcon_cv_detection_events_total");
    let keyframe_errors = metric_sum(&metrics, "falcon_cv_keyframe_errors_total");
    let kf_sum = metric_sum(&metrics, "falcon_cv_keyframe_total_seconds_sum");
    let kf_count = metric_sum(&metrics, "falcon_cv_keyframe_total_seconds_count");
    let detect_sum = metric_sum(&metrics, "falcon_cv_detect_seconds_sum");
    let detect_count = metric_sum(&metrics, "falcon_cv_detect_seconds_count");

    let avg_cpu_percent = (cpu_ticks as f64 / 100.0) / elapsed * 100.0; // Linux USER_HZ
    let report = json!({
        "skipped": false,
        "model_path": model.display().to_string(),
        "elapsed_seconds": elapsed,
        "keyframes_processed": keyframes,
        "keyframes_per_second": keyframes / elapsed,
        "keyframe_errors": keyframe_errors,
        "detection_events": detections,
        // Whole-keyframe pipeline latency (falcon_cv_keyframe_total_seconds).
        "mean_keyframe_seconds": if kf_count > 0.0 { kf_sum / kf_count } else { 0.0 },
        "keyframe_seconds": histogram_percentiles(&metrics, "falcon_cv_keyframe_total_seconds"),
        // Per-detector inference latency (falcon_cv_detect_seconds).
        "mean_detect_seconds": if detect_count > 0.0 { detect_sum / detect_count } else { 0.0 },
        "detect_seconds": histogram_percentiles(&metrics, "falcon_cv_detect_seconds"),
        "avg_cpu_percent": avg_cpu_percent,
        "peak_rss_bytes": peak_rss,
    });
    eprintln!(
        "cv: {keyframes:.0} keyframes ({:.2}/s), {detections:.0} detections, cpu {avg_cpu_percent:.1}%, peak rss {} MiB",
        keyframes / elapsed,
        peak_rss / (1024 * 1024)
    );
    report
}

/// Resolve `FALCON_BENCH_YOLO_MODEL` (raw value) to a real ONNX file, or return
/// the human-readable skip reason recorded in the report (A2). Taking the value
/// as an argument keeps the gate unit-testable without touching process env.
pub(super) fn resolve_yolo_model(raw: Option<OsString>) -> Result<PathBuf, String> {
    match raw {
        None => Err(format!("{YOLO_MODEL_ENV} is unset")),
        Some(value) if value.is_empty() => Err(format!("{YOLO_MODEL_ENV} is empty")),
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_file() {
                Ok(path)
            } else {
                Err(format!("{YOLO_MODEL_ENV}={} is not a file", path.display()))
            }
        }
    }
}

/// The `cv` result body when the scenario is model-gated out (schema
/// `falcon-bench/v1`): `skipped: true` plus the reason.
pub(super) fn cv_skipped(reason: &str) -> serde_json::Value {
    json!({ "skipped": true, "reason": reason })
}
