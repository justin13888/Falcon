//! Falcon e2e benchmark harness
//! ([operations/benchmarks](../../docs/operations/benchmarks.md) Layer 2).
//!
//! Spawns the **compiled `falcon` binary** as a child process with a
//! generated config of `synthetic://` cameras, measures via wall clock,
//! `/metrics` scrapes, and `/proc/<pid>`, and prints one JSON document
//! (schema `falcon-bench/v1`) on stdout; the human summary goes to stderr.
//!
//! Build the subject first: `cargo build --release -p falcon-server
//! --features dev-noauth` (the harness runs with `auth.enabled = false`).

#![allow(clippy::print_stderr, clippy::print_stdout)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::json;
use testkit::ConfigBuilder;

/// Environment variable that gates the model-dependent `cv` scenario (A2):
/// it must point at a real ONNX file, else `cv` is skipped and reported so.
const YOLO_MODEL_ENV: &str = "FALCON_BENCH_YOLO_MODEL";

#[derive(Parser, Debug)]
#[command(
    name = "falcon-bench",
    about = "Falcon end-to-end benchmark harness (docs/operations/benchmarks.md)"
)]
struct Args {
    /// Scenario: record-throughput | graphql-search | boot-to-ready | cv | all
    /// (`cv` is model-gated: skipped unless FALCON_BENCH_YOLO_MODEL points at a
    /// real ONNX file).
    #[arg(long, default_value = "all")]
    scenario: String,
    /// Path to the falcon binary. Build with:
    /// cargo build --release -p falcon-server --features dev-noauth
    #[arg(long, env = "FALCON_BIN", default_value = "target/release/falcon")]
    falcon_bin: PathBuf,
    /// Number of synthetic cameras.
    #[arg(long, default_value_t = 4)]
    cameras: u32,
    /// Frames per second per camera.
    #[arg(long, default_value_t = 30)]
    fps: u32,
    /// Measured recording window in seconds.
    #[arg(long, default_value_t = 60)]
    duration: u64,
    /// GraphQL query iterations for latency percentiles.
    #[arg(long, default_value_t = 200)]
    queries: u32,
    /// Data directory (database + segments). Defaults to a temp dir; point
    /// at the real surveillance disk for on-device runs.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn main() {
    let args = Args::parse();
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = args
        .data_dir
        .clone()
        .unwrap_or_else(|| tmp.path().to_path_buf());
    std::fs::create_dir_all(&data_dir).expect("create data dir");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let report = rt.block_on(run(&args, &data_dir));

    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &report).expect("write report");
    let _ = writeln!(stdout);
}

async fn run(args: &Args, data_dir: &Path) -> serde_json::Value {
    let mut results = serde_json::Map::new();
    let all = args.scenario == "all";

    if all || args.scenario == "boot-to-ready" {
        results.insert("boot_to_ready".into(), boot_to_ready(args, data_dir).await);
    }
    if all || args.scenario == "record-throughput" || args.scenario == "graphql-search" {
        let (record, search) = record_and_search(args, data_dir).await;
        if all || args.scenario == "record-throughput" {
            results.insert("record_throughput".into(), record);
        }
        if all || args.scenario == "graphql-search" {
            results.insert("graphql_search".into(), search);
        }
    }
    // `cv` always contributes a result under `all`; it resolves to a skip
    // stub when no model is available (A2) so `all` never fails on its account.
    if all || args.scenario == "cv" {
        results.insert("cv".into(), cv(args, data_dir).await);
    }
    if results.is_empty() {
        eprintln!("unknown scenario `{}`", args.scenario);
        std::process::exit(2);
    }

    json!({
        "schema": "falcon-bench/v1",
        "recorded_at": chrono::Utc::now().to_rfc3339(),
        "config": {
            "cameras": args.cameras,
            "fps": args.fps,
            "duration_seconds": args.duration,
            "queries": args.queries,
        },
        "results": results,
    })
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

/// Cold boot (fresh DB) and warm boot (existing DB): spawn → `/health/ready`
/// 200; then SIGTERM → clean exit (drain time).
async fn boot_to_ready(args: &Args, data_dir: &Path) -> serde_json::Value {
    let dir = data_dir.join("boot");
    std::fs::create_dir_all(&dir).expect("boot dir");
    let mut out = serde_json::Map::new();
    for phase in ["cold", "warm"] {
        let mut server = Server::spawn(args, &dir, 0, None);
        let boot = server.wait_ready().await;
        let stopped = Instant::now();
        server.sigterm();
        let exit = server.wait_exit();
        out.insert(
            phase.into(),
            json!({
                "boot_to_ready_seconds": boot.as_secs_f64(),
                "sigterm_to_exit_seconds": stopped.elapsed().min(exit).as_secs_f64(),
            }),
        );
        eprintln!(
            "boot-to-ready [{phase}]: ready in {:.3}s, drained in {:.3}s",
            boot.as_secs_f64(),
            exit.as_secs_f64()
        );
    }
    serde_json::Value::Object(out)
}

/// One recording window over N synthetic cameras, then GraphQL latency
/// percentiles against the rows it produced. Shares a server so the search
/// scenario queries realistic data.
async fn record_and_search(args: &Args, data_dir: &Path) -> (serde_json::Value, serde_json::Value) {
    let dir = data_dir.join("record");
    std::fs::create_dir_all(&dir).expect("record dir");
    let mut server = Server::spawn(args, &dir, args.cameras, None);
    let ready = server.wait_ready().await;
    eprintln!(
        "record-throughput: {} cameras @ {} fps for {}s (ready in {:.2}s)…",
        args.cameras,
        args.fps,
        args.duration,
        ready.as_secs_f64()
    );

    let cpu_start = server.cpu_ticks();
    let wall = Instant::now();
    tokio::time::sleep(Duration::from_secs(args.duration)).await;
    let elapsed = wall.elapsed().as_secs_f64();
    let cpu_ticks = server.cpu_ticks().saturating_sub(cpu_start);

    let metrics = server.scrape_metrics().await;
    let segments = metric_sum(&metrics, "falcon_recorder_segments_total");
    let frames = metric_sum(&metrics, "falcon_recorder_frames_recorded_total");
    let frames_skipped = metric_sum(&metrics, "falcon_recorder_frames_skipped_total");
    let upload_sum = metric_sum(&metrics, "falcon_recorder_segment_upload_seconds_sum");
    let upload_count = metric_sum(&metrics, "falcon_recorder_segment_upload_seconds_count");

    let ticks_per_sec = 100.0; // Linux USER_HZ
    let avg_cpu_percent = (cpu_ticks as f64 / ticks_per_sec) / elapsed * 100.0;
    let record = json!({
        "elapsed_seconds": elapsed,
        "segments_written": segments,
        "segments_per_second": segments / elapsed,
        "frames_recorded": frames,
        "frames_skipped": frames_skipped,
        "frames_per_second": frames / elapsed,
        "mean_segment_upload_seconds": if upload_count > 0.0 { upload_sum / upload_count } else { 0.0 },
        "avg_cpu_percent": avg_cpu_percent,
        "peak_rss_bytes": server.peak_rss_bytes(),
    });
    eprintln!(
        "record-throughput: {segments:.0} segments ({:.2}/s), {frames:.0} frames ({frames_skipped:.0} skipped), cpu {avg_cpu_percent:.1}%, peak rss {} MiB",
        segments / elapsed,
        server.peak_rss_bytes() / (1024 * 1024)
    );

    // GraphQL latency over the rows the window produced (dev-noauth: no token).
    let first_camera = server
        .graphql("{ cameras { id } }")
        .await
        .pointer("/data/cameras/0/id")
        .and_then(|v| v.as_str().map(str::to_string))
        .expect("at least one camera row");
    let recordings_query = format!(
        "{{ recordings(cameraId: \"{first_camera}\", limit: 50) {{ id cameraId status }} }}"
    );
    let mut latencies = serde_json::Map::new();
    for (name, query) in [
        ("recordings", recordings_query.as_str()),
        ("cameras", "{ cameras { id name state } }"),
        (
            "detection_events",
            "{ detectionEvents(limit: 50) { id cameraId label occurredAt } }",
        ),
    ] {
        let mut samples = Vec::with_capacity(args.queries as usize);
        for _ in 0..args.queries {
            let started = Instant::now();
            server.graphql(query).await;
            samples.push(started.elapsed().as_secs_f64());
        }
        samples.sort_by(f64::total_cmp);
        let pct = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize];
        eprintln!(
            "graphql-search [{name}]: p50 {:.2}ms p95 {:.2}ms p99 {:.2}ms",
            pct(0.50) * 1e3,
            pct(0.95) * 1e3,
            pct(0.99) * 1e3
        );
        latencies.insert(
            name.into(),
            json!({
                "iterations": args.queries,
                "p50_seconds": pct(0.50),
                "p95_seconds": pct(0.95),
                "p99_seconds": pct(0.99),
            }),
        );
    }

    server.sigterm();
    server.wait_exit();
    (record, serde_json::Value::Object(latencies))
}

/// Model-gated CV throughput scenario (A2). Drives the release binary with
/// detection enabled against the ONNX model in `FALCON_BENCH_YOLO_MODEL`, then
/// reads Falcon's own `falcon_cv_*` counters over the recording window. If the
/// env var is unset or does not point at a file the scenario is **skipped** and
/// reported as such — no server is spawned and the harness still exits 0. Per
/// D3 the harness stays a thin driver: throughput/latency numbers come straight
/// from Falcon's Prometheus histograms.
async fn cv(args: &Args, data_dir: &Path) -> serde_json::Value {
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
fn resolve_yolo_model(raw: Option<OsString>) -> Result<PathBuf, String> {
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
fn cv_skipped(reason: &str) -> serde_json::Value {
    json!({ "skipped": true, "reason": reason })
}

// ---------------------------------------------------------------------------
// Child-process plumbing
// ---------------------------------------------------------------------------

struct Server {
    child: Child,
    base: String,
    ops_base: String,
}

impl Server {
    /// Spawn the falcon binary with `cameras` synthetic cameras, data under
    /// `dir`, and ephemeral main/ops ports. When `detection_model` is `Some`,
    /// the cameras run object detection against that ONNX model (the `cv`
    /// scenario); otherwise CV is off so the recording path is measured alone.
    fn spawn(args: &Args, dir: &Path, cameras: u32, detection_model: Option<&Path>) -> Self {
        let port = free_port();
        let ops_port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let ops_bind = format!("127.0.0.1:{ops_port}");

        let mut builder = ConfigBuilder::in_memory()
            .bind(&bind)
            .metrics_bind(&ops_bind)
            .enable_ui(false)
            .public_origin(url::Url::parse(&format!("http://{bind}")).expect("origin"))
            .database_url(format!(
                "sqlite://{}?mode=rwc",
                dir.join("falcon.sqlite").display()
            ))
            .storage_filesystem(dir.join("segments"));
        for i in 0..cameras {
            let id = falcon_core::CameraId::new();
            let mut cam = testkit::synthetic_camera_config(id);
            cam.url = url::Url::parse(&format!(
                "synthetic://bench-{i}/stream?fps={}&keyframe_every={}",
                args.fps, args.fps
            ))
            .expect("camera url");
            // CV runs only for the `cv` scenario; face recognition stays off.
            cam.detection_enabled = detection_model.is_some();
            cam.face_enabled = false;
            builder = builder.with_camera(format!("bench_{i}"), cam);
        }
        let cfg_path = dir.join("falcon.toml");
        builder.write_toml(&cfg_path);

        let mut command = Command::new(&args.falcon_bin);
        command
            .args(["--config", cfg_path.to_str().expect("utf8 path"), "serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // The gating var is `FALCON_`-prefixed, so figment's env overlay
            // would otherwise reject it as an unknown config key (the config
            // denies unknown fields). Never leak it into the child.
            .env_remove(YOLO_MODEL_ENV);
        if let Some(model) = detection_model {
            // Point the global detector at the real model via the `FALCON_*`
            // env overlay (the generated TOML carries only the default path).
            command
                .env("FALCON_DETECTION__ENABLED", "true")
                .env("FALCON_DETECTION__MODEL_PATH", model);
        }
        let child = command.spawn().unwrap_or_else(|e| {
            panic!(
                "spawn {}: {e}. Build it with: cargo build --release -p falcon-server --features dev-noauth",
                args.falcon_bin.display()
            )
        });
        Self {
            child,
            base: format!("http://{bind}"),
            ops_base: format!("http://{ops_bind}"),
        }
    }

    async fn wait_ready(&mut self) -> Duration {
        let started = Instant::now();
        let client = reqwest::Client::new();
        let deadline = started + Duration::from_secs(60);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "falcon exited during boot ({status}). If it refused to start without auth, \
                     rebuild with --features dev-noauth"
                );
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("falcon never became ready");
            }
            if let Ok(resp) = client
                .get(format!("{}/health/ready", self.base))
                .send()
                .await
                && resp.status() == reqwest::StatusCode::OK
            {
                return started.elapsed();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn scrape_metrics(&self) -> String {
        reqwest::get(format!("{}/metrics", self.ops_base))
            .await
            .expect("metrics scrape")
            .text()
            .await
            .expect("metrics body")
    }

    async fn graphql(&self, query: &str) -> serde_json::Value {
        let resp: serde_json::Value = reqwest::Client::new()
            .post(format!("{}/graphql", self.base))
            .json(&json!({ "query": query }))
            .send()
            .await
            .expect("graphql request")
            .json()
            .await
            .expect("graphql body");
        assert!(
            resp.get("errors").is_none_or(serde_json::Value::is_null),
            "graphql errors: {resp}"
        );
        resp
    }

    /// utime + stime in clock ticks from `/proc/<pid>/stat`.
    fn cpu_ticks(&self) -> u64 {
        let stat =
            std::fs::read_to_string(format!("/proc/{}/stat", self.child.id())).unwrap_or_default();
        // utime/stime are fields 14+15 (1-indexed) — fields 12+13 of the
        // remainder after the parenthesized comm field.
        let after = stat.rsplit(") ").next().unwrap_or("");
        let fields: Vec<&str> = after.split_whitespace().collect();
        let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
        let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
        utime + stime
    }

    /// Peak RSS in bytes from `/proc/<pid>/status` VmHWM (kernel-tracked
    /// high-water mark — no sampling loop needed).
    fn peak_rss_bytes(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))
            .unwrap_or_default();
        status
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map_or(0, |kb| kb * 1024)
    }

    fn sigterm(&self) {
        let _ = Command::new("kill")
            .args(["-s", "TERM", &self.child.id().to_string()])
            .status();
    }

    fn wait_exit(&mut self) -> Duration {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(40);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                return started.elapsed();
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return started.elapsed();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Sum every sample of a metric family across label sets. Histogram `_sum` /
/// `_count` series are addressed by their full suffixed name.
fn metric_sum(exposition: &str, family: &str) -> f64 {
    exposition
        .lines()
        .filter(|line| {
            !line.starts_with('#')
                && (line.starts_with(&format!("{family}{{"))
                    || line.starts_with(&format!("{family} ")))
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// Approximate p50/p95/p99 (seconds) of a Prometheus histogram family from its
/// `_bucket` series, aggregated across label sets. Returns JSON `null` when the
/// histogram has no observations yet (nothing the driver could report). The
/// interpolation matches PromQL `histogram_quantile`.
fn histogram_percentiles(exposition: &str, family: &str) -> serde_json::Value {
    let buckets = parse_histogram_buckets(exposition, family);
    match (
        histogram_quantile(&buckets, 0.50),
        histogram_quantile(&buckets, 0.95),
        histogram_quantile(&buckets, 0.99),
    ) {
        (Some(p50), Some(p95), Some(p99)) => json!({
            "p50_seconds": p50,
            "p95_seconds": p95,
            "p99_seconds": p99,
        }),
        _ => serde_json::Value::Null,
    }
}

/// Cumulative `(le, count)` pairs for `family`, summed across every label set
/// and sorted ascending by upper bound (`+Inf` last).
fn parse_histogram_buckets(exposition: &str, family: &str) -> Vec<(f64, f64)> {
    let bucket = format!("{family}_bucket");
    let mut by_le: HashMap<String, f64> = HashMap::new();
    for line in exposition.lines() {
        if line.starts_with('#') || !line.starts_with(&bucket) {
            continue;
        }
        let (Some(le), Some(value)) = (
            label_value(line, "le"),
            line.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok()),
        ) else {
            continue;
        };
        *by_le.entry(le).or_insert(0.0) += value;
    }
    let mut buckets: Vec<(f64, f64)> = by_le
        .into_iter()
        .map(|(le, count)| {
            let bound = if le == "+Inf" {
                f64::INFINITY
            } else {
                le.parse::<f64>().unwrap_or(f64::INFINITY)
            };
            (bound, count)
        })
        .collect();
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    buckets
}

/// Linear-interpolated quantile over cumulative histogram buckets (PromQL
/// `histogram_quantile` semantics). `None` if there are no observations.
fn histogram_quantile(buckets: &[(f64, f64)], q: f64) -> Option<f64> {
    let total = buckets.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let rank = q * total;
    let mut prev_bound = 0.0;
    let mut prev_count = 0.0;
    for &(bound, count) in buckets {
        if count >= rank {
            // The +Inf bucket has no finite upper edge to interpolate into;
            // PromQL returns the highest finite bound in that case.
            if bound.is_infinite() {
                return Some(prev_bound);
            }
            let frac = if count > prev_count {
                (rank - prev_count) / (count - prev_count)
            } else {
                0.0
            };
            return Some(prev_bound + frac * (bound - prev_bound));
        }
        prev_bound = bound;
        prev_count = count;
    }
    Some(prev_bound)
}

/// Value of the `key="…"` label in a Prometheus exposition line.
fn label_value(line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_gate_unset_is_skip() {
        let reason = resolve_yolo_model(None).unwrap_err();
        assert!(reason.contains("unset"), "reason: {reason}");
    }

    #[test]
    fn model_gate_empty_is_skip() {
        let reason = resolve_yolo_model(Some(OsString::new())).unwrap_err();
        assert!(reason.contains("empty"), "reason: {reason}");
    }

    #[test]
    fn model_gate_missing_file_is_skip() {
        let reason =
            resolve_yolo_model(Some(OsString::from("/no/such/yolo-model.onnx"))).unwrap_err();
        assert!(reason.contains("is not a file"), "reason: {reason}");
    }

    #[test]
    fn model_gate_real_file_resolves() {
        let file = tempfile::NamedTempFile::new().expect("temp model");
        let path = resolve_yolo_model(Some(file.path().as_os_str().to_owned()))
            .expect("existing file resolves");
        assert_eq!(path, file.path());
    }

    #[test]
    fn cv_skipped_report_shape() {
        let value = cv_skipped("FALCON_BENCH_YOLO_MODEL is unset");
        assert_eq!(value["skipped"], serde_json::Value::Bool(true));
        assert_eq!(value["reason"], "FALCON_BENCH_YOLO_MODEL is unset");
        // The skip stub carries no measurement fields.
        assert!(value.get("keyframes_processed").is_none());
    }

    #[test]
    fn histogram_percentiles_null_without_observations() {
        assert!(histogram_percentiles("", "falcon_cv_detect_seconds").is_null());
        // Buckets present but empty (count 0) still means nothing to report.
        let empty = "falcon_cv_detect_seconds_bucket{detector=\"yolo\",le=\"+Inf\"} 0\n";
        assert!(histogram_percentiles(empty, "falcon_cv_detect_seconds").is_null());
    }

    #[test]
    fn histogram_percentiles_interpolate_across_detectors() {
        // Two detector label sets; buckets aggregate to 10 observations, all in
        // (0.05, 0.1]. p50 interpolates inside that bucket, p99 stays ≤ 0.1.
        let expo = "\
falcon_cv_detect_seconds_bucket{detector=\"a\",le=\"0.01\"} 0
falcon_cv_detect_seconds_bucket{detector=\"a\",le=\"0.05\"} 0
falcon_cv_detect_seconds_bucket{detector=\"a\",le=\"0.1\"} 4
falcon_cv_detect_seconds_bucket{detector=\"a\",le=\"+Inf\"} 4
falcon_cv_detect_seconds_bucket{detector=\"b\",le=\"0.01\"} 0
falcon_cv_detect_seconds_bucket{detector=\"b\",le=\"0.05\"} 0
falcon_cv_detect_seconds_bucket{detector=\"b\",le=\"0.1\"} 6
falcon_cv_detect_seconds_bucket{detector=\"b\",le=\"+Inf\"} 6
";
        let value = histogram_percentiles(expo, "falcon_cv_detect_seconds");
        let p50 = value["p50_seconds"].as_f64().expect("p50");
        let p99 = value["p99_seconds"].as_f64().expect("p99");
        assert!(p50 > 0.05 && p50 <= 0.1, "p50 = {p50}");
        assert!(p99 > 0.05 && p99 <= 0.1, "p99 = {p99}");
        assert!(p99 >= p50, "p99 {p99} < p50 {p50}");
    }

    #[test]
    fn histogram_quantile_uses_finite_bound_in_inf_bucket() {
        // Half the mass lands beyond the last finite bound; the quantile there
        // pins to that bound rather than +Inf.
        let buckets = vec![(0.1, 5.0), (f64::INFINITY, 10.0)];
        assert_eq!(histogram_quantile(&buckets, 0.9), Some(0.1));
    }
}
