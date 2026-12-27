//! Detection throughput and latency, with a real model.
//!
//! It measures neither yet (#153): the synthetic cameras' frames are not
//! H.264, so none decodes, `frames_analysed` stays 0 and both latencies are
//! `null`. `cpu-budget` measures analysis on real video.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use super::Args;
use super::scrape::{metric_sum, summary_quantile};
use super::server::Server;

/// Environment variable that gates the model-dependent `cv` scenario: it must
/// point at a real ONNX file, else `cv` is skipped and reported so.
pub(super) const YOLO_MODEL_ENV: &str = "FALCON_BENCH_YOLO_MODEL";

/// Model-gated CV throughput scenario. Drives the release binary with
/// detection enabled against the ONNX model in `FALCON_BENCH_YOLO_MODEL`, then
/// reads the camera analyzers' own metrics over the recording window. If the
/// env var is unset or does not point at a file the scenario is **skipped**
/// and reported as such — no server is spawned and the harness still exits 0.
/// The harness stays a thin driver: throughput/latency numbers come
/// straight from Falcon's Prometheus summaries.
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

    let frames = metric_sum(&metrics, "falcon_vision_frames_analysed_total");
    let detections = metric_sum(&metrics, "falcon_cv_detection_events_total");
    let avg_cpu_percent = (cpu_ticks as f64 / 100.0) / elapsed * 100.0; // Linux USER_HZ
    let report = json!({
        "skipped": false,
        "model_path": model.display().to_string(),
        "elapsed_seconds": elapsed,
        "frames_analysed": frames,
        "frames_analysed_per_second": frames / elapsed,
        "decode_failures": metric_sum(&metrics, "falcon_cv_decode_failures_total"),
        "detection_events": detections,
        // From a frame's arrival to its result.
        "analysis_lag_seconds": latency(&metrics, "falcon_vision_analysis_lag_seconds"),
        // One detector run, over a batch of regions.
        "inference_seconds": latency(&metrics, "falcon_vision_inference_seconds"),
        "avg_cpu_percent": avg_cpu_percent,
        "peak_rss_bytes": peak_rss,
    });
    eprintln!(
        "cv: {frames:.0} frames analysed ({:.2}/s), {detections:.0} detections, cpu {avg_cpu_percent:.1}%, peak rss {} MiB",
        frames / elapsed,
        peak_rss / (1024 * 1024)
    );
    report
}

/// The mean, p50, p95 and p99 of a summary `family` in seconds, or JSON
/// `null` when it has no observations.
pub(super) fn latency(exposition: &str, family: &str) -> serde_json::Value {
    let count = metric_sum(exposition, &format!("{family}_count"));
    if count <= 0.0 {
        return serde_json::Value::Null;
    }
    json!({
        "mean_seconds": metric_sum(exposition, &format!("{family}_sum")) / count,
        "p50_seconds": summary_quantile(exposition, family, "0.5"),
        "p95_seconds": summary_quantile(exposition, family, "0.95"),
        "p99_seconds": summary_quantile(exposition, family, "0.99"),
    })
}

/// Resolve `FALCON_BENCH_YOLO_MODEL` (raw value) to a real ONNX file, or
/// return the human-readable skip reason recorded in the report. Taking the
/// value as an argument keeps the gate unit-testable without touching process
/// env.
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
