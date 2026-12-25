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

mod cpu_budget;
mod cv;
mod recovery;
mod scrape;
mod server;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::json;

use cv::cv;
use recovery::crash_recovery;
use scrape::metric_sum;
use server::Server;

#[derive(Parser, Debug)]
#[command(
    name = "falcon-bench",
    about = "Falcon end-to-end benchmark harness (docs/operations/benchmarks.md)"
)]
struct Args {
    /// Scenario: record-throughput | api-search | boot-to-ready | cv |
    /// crash-recovery | all (`cv` is model-gated: skipped unless
    /// FALCON_BENCH_YOLO_MODEL points at a real ONNX file), or cpu-budget,
    /// the release gate, which is never part of `all` and exits non-zero
    /// unless every budget holds.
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
    /// crash-recovery: number of SIGKILL → reconcile → restart iterations.
    #[arg(long, default_value_t = 5)]
    iterations: u32,
    /// crash-recovery: recording window in seconds before each SIGKILL, so
    /// several segments per camera are written and one is in flight at kill
    /// time.
    #[arg(long, default_value_t = 20)]
    steady_seconds: u64,
    /// cpu-budget: also cap falcon with a cgroup CPU quota of this many
    /// percent of one core, through `systemd-run --user --scope`, to
    /// emulate cores slower than the host's. The CPU budget is then a share
    /// of the quota. Off by default: the four pinned cores already cap
    /// falcon at 400%.
    #[arg(long)]
    cpu_quota: Option<u32>,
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
    // A gate scenario that did not pass fails the process.
    if report.pointer("/results/cpu_budget/pass") == Some(&serde_json::Value::Bool(false)) {
        std::process::exit(1);
    }
}

async fn run(args: &Args, data_dir: &Path) -> serde_json::Value {
    let mut results = serde_json::Map::new();
    let all = args.scenario == "all";

    if all || args.scenario == "boot-to-ready" {
        results.insert("boot_to_ready".into(), boot_to_ready(args, data_dir).await);
    }
    if all || args.scenario == "record-throughput" || args.scenario == "api-search" {
        let (record, search) = record_and_search(args, data_dir).await;
        if all || args.scenario == "record-throughput" {
            results.insert("record_throughput".into(), record);
        }
        if all || args.scenario == "api-search" {
            results.insert("api_search".into(), search);
        }
    }
    // `cv` always contributes a result under `all`; it resolves to a skip
    // stub when no model is available (A2) so `all` never fails on its account.
    if all || args.scenario == "cv" {
        results.insert("cv".into(), cv(args, data_dir).await);
    }
    if all || args.scenario == "crash-recovery" {
        results.insert(
            "crash_recovery".into(),
            crash_recovery(args, data_dir).await,
        );
    }
    if args.scenario == "cpu-budget" {
        let result = match cpu_budget::run(args, data_dir).await {
            Ok(report) => report,
            Err(reason) => {
                eprintln!("cpu-budget: cannot run — {reason}");
                json!({ "pass": false, "failures": [reason] })
            }
        };
        results.insert("cpu_budget".into(), result);
    }
    if results.is_empty() {
        eprintln!("unknown scenario `{}`", args.scenario);
        std::process::exit(2);
    }

    json!({
        "schema": "falcon-bench/v1",
        "recorded_at": jiff::Timestamp::now().to_string(),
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

/// Cold boot (fresh DB) and warm boot (existing DB): spawn → `/readyz`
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
    let frames_without_motion = metric_sum(&metrics, "falcon_recorder_frames_without_motion_total");
    let append_sum = metric_sum(&metrics, "falcon_recorder_segment_append_seconds_sum");
    let append_count = metric_sum(&metrics, "falcon_recorder_segment_append_seconds_count");
    let seal_sum = metric_sum(&metrics, "falcon_recorder_chunk_seal_seconds_sum");
    let chunks_sealed = metric_sum(&metrics, "falcon_recorder_chunk_seal_seconds_count");

    let ticks_per_sec = 100.0; // Linux USER_HZ
    let avg_cpu_percent = (cpu_ticks as f64 / ticks_per_sec) / elapsed * 100.0;
    let record = json!({
        "elapsed_seconds": elapsed,
        "segments_written": segments,
        "segments_per_second": segments / elapsed,
        "frames_recorded": frames,
        "frames_without_motion": frames_without_motion,
        "frames_per_second": frames / elapsed,
        "mean_segment_append_seconds": if append_count > 0.0 { append_sum / append_count } else { 0.0 },
        // One backend write (one fsync on a filesystem backend) per chunk.
        "chunks_sealed": chunks_sealed,
        "mean_chunk_seal_seconds": if chunks_sealed > 0.0 { seal_sum / chunks_sealed } else { 0.0 },
        "avg_cpu_percent": avg_cpu_percent,
        "peak_rss_bytes": server.peak_rss_bytes(),
    });
    eprintln!(
        "record-throughput: {segments:.0} segments ({:.2}/s), {frames:.0} frames ({frames_without_motion:.0} without motion), cpu {avg_cpu_percent:.1}%, peak rss {} MiB",
        segments / elapsed,
        server.peak_rss_bytes() / (1024 * 1024)
    );

    // API latency over the rows the window produced (dev-noauth: any token).
    let first_camera = server
        .api_get("/cameras")
        .await
        .pointer("/0/id")
        .and_then(|v| v.as_str().map(str::to_string))
        .expect("at least one camera row");
    let recordings_path = format!("/cameras/{first_camera}/recordings?limit=50");
    let mut latencies = serde_json::Map::new();
    for (name, path) in [
        ("recordings", recordings_path.as_str()),
        ("cameras", "/cameras"),
        ("detection_events", "/detections?limit=50"),
    ] {
        let mut samples = Vec::with_capacity(args.queries as usize);
        for _ in 0..args.queries {
            let started = Instant::now();
            server.api_get(path).await;
            samples.push(started.elapsed().as_secs_f64());
        }
        samples.sort_by(f64::total_cmp);
        let pct = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize];
        eprintln!(
            "api-search [{name}]: p50 {:.2}ms p95 {:.2}ms p99 {:.2}ms",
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

#[cfg(test)]
mod tests;
