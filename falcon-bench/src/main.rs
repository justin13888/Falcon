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

use std::collections::{HashMap, HashSet};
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

/// Crash-to-ready budget asserted (recorded, not gated — benchmarks.md D4)
/// per iteration, from [backup-restore.md](../../docs/operations/backup-restore.md).
const READY_BUDGET_SECONDS: f64 = 30.0;

/// `crash-recovery`: N repeated SIGKILLs of the running server under active
/// recording load, against a **persistent** data dir. After each kill, with
/// the process down: `PRAGMA quick_check(1)` on the database, storage/DB
/// divergence in both directions (rows-without-bytes / bytes-without-rows),
/// then a restart whose `/readyz` time is that iteration's
/// crash-to-ready sample.
///
/// **SIGKILL is not power loss** (benchmarks.md D5): the kernel still owns
/// and flushes the page cache, so every completed write reaches disk. This
/// measures process-crash recovery only and must not be cited as power-loss
/// safety (backup-restore.md A3 stays open).
async fn crash_recovery(args: &Args, data_dir: &Path) -> serde_json::Value {
    let dir = data_dir.join("crash");
    std::fs::create_dir_all(&dir).expect("crash dir");
    let db_path = dir.join("falcon.sqlite");
    let storage_root = dir.join("segments");
    let divergence_bound = u64::from(args.cameras);

    let mut server = Server::spawn(args, &dir, args.cameras, None);
    let cold = server.wait_ready().await;
    eprintln!(
        "crash-recovery: {} cameras @ {} fps, {} × (record {}s → SIGKILL → reconcile → restart); cold boot {:.2}s",
        args.cameras,
        args.fps,
        args.iterations,
        args.steady_seconds,
        cold.as_secs_f64()
    );

    let mut ready_samples: Vec<f64> = Vec::with_capacity(args.iterations as usize);
    let mut details = Vec::with_capacity(args.iterations as usize);
    let mut quick_check_failures = 0u64;
    let mut max_rows_without_bytes = 0u64;
    let mut max_bytes_without_rows = 0u64;
    let mut cpu_percent_sum = 0.0;
    let mut peak_rss: u64 = 0;

    for index in 0..args.iterations {
        // Steady recording load: several segments per camera land and one is
        // in flight per camera at kill time. CPU/RSS are sampled over this
        // window only (boots and kills excluded).
        let cpu_start = server.cpu_ticks();
        let wall = Instant::now();
        tokio::time::sleep(Duration::from_secs(args.steady_seconds)).await;
        let elapsed = wall.elapsed().as_secs_f64();
        let cpu_ticks = server.cpu_ticks().saturating_sub(cpu_start);
        cpu_percent_sum += (cpu_ticks as f64 / 100.0) / elapsed * 100.0; // Linux USER_HZ
        peak_rss = peak_rss.max(server.peak_rss_bytes());

        server.sigkill();
        server.wait_exit();

        // Reconcile with the process down.
        let quick_check = quick_check_ok(&db_path).await;
        quick_check_failures += u64::from(!quick_check);
        let db_keys = match sealed_chunk_keys(&db_path).await {
            Ok(keys) => keys,
            Err(e) => {
                eprintln!("crash-recovery [{index}]: enumerating chunk rows failed: {e}");
                HashSet::new()
            }
        };
        let disk_keys = media_object_keys(&storage_root);
        let (rows_without_bytes, bytes_without_rows) = divergence(&db_keys, &disk_keys);
        max_rows_without_bytes = max_rows_without_bytes.max(rows_without_bytes);
        max_bytes_without_rows = max_bytes_without_rows.max(bytes_without_rows);

        // Restart against the same data dir; this ready time is the
        // iteration's crash-to-ready sample.
        server = Server::spawn(args, &dir, args.cameras, None);
        let ready_seconds = server.wait_ready().await.as_secs_f64();
        ready_samples.push(ready_seconds);

        let violated = !quick_check
            || ready_seconds > READY_BUDGET_SECONDS
            || rows_without_bytes > divergence_bound
            || bytes_without_rows > divergence_bound;
        let (paint, reset) = if violated {
            ("\x1b[31m", "\x1b[0m")
        } else {
            ("", "")
        };
        eprintln!(
            "{paint}crash-recovery [{index}]: ready {ready_seconds:.3}s, quick_check {}, \
             {} rows / {} objects, rows_without_bytes {rows_without_bytes}, \
             bytes_without_rows {bytes_without_rows}{reset}",
            if quick_check { "ok" } else { "FAILED" },
            db_keys.len(),
            disk_keys.len(),
        );
        details.push(json!({
            "index": index,
            "ready_seconds": ready_seconds,
            "quick_check": quick_check,
            "rows_without_bytes": rows_without_bytes,
            "bytes_without_rows": bytes_without_rows,
        }));
    }
    server.sigterm();
    server.wait_exit();

    let iterations = ready_samples.len();
    let max_ready = ready_samples.iter().copied().fold(0.0f64, f64::max);
    let mean_ready = if iterations == 0 {
        0.0
    } else {
        ready_samples.iter().sum::<f64>() / iterations as f64
    };
    let avg_cpu_percent = if iterations == 0 {
        0.0
    } else {
        cpu_percent_sum / iterations as f64
    };
    json!({
        "iterations": args.iterations,
        "cameras": args.cameras,
        "steady_seconds": args.steady_seconds,
        "max_ready_seconds": max_ready,
        "mean_ready_seconds": mean_ready,
        "ready_seconds": sample_percentiles(&ready_samples),
        "quick_check_failures": quick_check_failures,
        "max_rows_without_bytes": max_rows_without_bytes,
        "max_bytes_without_rows": max_bytes_without_rows,
        "avg_cpu_percent": avg_cpu_percent,
        "peak_rss_bytes": peak_rss,
        // Assertions: recorded, never gating (benchmarks.md D4).
        "ready_within_budget": ready_samples.iter().all(|&r| r <= READY_BUDGET_SECONDS),
        "integrity_ok": quick_check_failures == 0,
        "divergence_within_bound": max_rows_without_bytes <= divergence_bound
            && max_bytes_without_rows <= divergence_bound,
        "iterations_detail": details,
    })
}

/// p50/p95/p99 over raw samples (nearest-rank on the sorted vector, matching
/// the `api-search` percentiles), in the same JSON shape as the `cv`
/// histogram quantiles. `null` when fewer than 2 samples exist.
fn sample_percentiles(samples: &[f64]) -> serde_json::Value {
    if samples.len() < 2 {
        return serde_json::Value::Null;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pct = |p: f64| sorted[((sorted.len() - 1) as f64 * p) as usize];
    json!({
        "p50_seconds": pct(0.50),
        "p95_seconds": pct(0.95),
        "p99_seconds": pct(0.99),
    })
}

/// `PRAGMA quick_check(1)` against the (offline) SQLite file: `true` only for
/// the single row `ok`. A database that cannot even be opened — e.g. a
/// corrupted header — is a failed check, not an error to hide.
async fn quick_check_ok(db_path: &Path) -> bool {
    match quick_check_rows(db_path).await {
        Ok(rows) => rows.len() == 1 && rows.first().is_some_and(|row| row == "ok"),
        Err(e) => {
            eprintln!("quick_check on {}: {e}", db_path.display());
            false
        }
    }
}

async fn quick_check_rows(db_path: &Path) -> Result<Vec<String>, sqlx::Error> {
    let mut conn = sqlite_connect(db_path).await?;
    let rows: Vec<(String,)> = sqlx::query_as("PRAGMA quick_check(1)")
        .fetch_all(&mut conn)
        .await?;
    let _ = sqlx::Connection::close(conn).await;
    Ok(rows.into_iter().map(|(row,)| row).collect())
}

/// Every sealed chunk's `storage_key` in the database. An open chunk lives in
/// the spool, not the backend, so it has no object to agree with.
async fn sealed_chunk_keys(db_path: &Path) -> Result<HashSet<String>, sqlx::Error> {
    let mut conn = sqlite_connect(db_path).await?;
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT storage_key FROM chunks WHERE state = 'sealed'")
            .fetch_all(&mut conn)
            .await?;
    let _ = sqlx::Connection::close(conn).await;
    Ok(rows.into_iter().map(|(key,)| key).collect())
}

async fn sqlite_connect(db_path: &Path) -> Result<sqlx::SqliteConnection, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .connect()
        .await
}

/// Storage keys of every *chunk* object under the filesystem storage root:
/// files named `*.chunk` (adr/0008). Init segments are per-recording
/// objects carried by `recordings.init_storage_key`, not `chunks` rows (the
/// orphan sweeper makes the same distinction), and other files (e.g. the
/// `_falcon/readiness-probe` object) are not footage, so neither belongs in
/// the row/object reconciliation.
fn media_object_keys(root: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    collect_media_keys(root, root, &mut keys);
    keys
}

fn collect_media_keys(root: &Path, dir: &Path, keys: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_media_keys(root, &path, keys);
        } else if path.extension().is_some_and(|ext| ext == "chunk")
            && let Ok(rel) = path.strip_prefix(root)
        {
            // Storage keys are '/'-separated; the harness is Linux-only
            // (it reads /proc), so the OS path separator already matches.
            keys.insert(rel.to_string_lossy().into_owned());
        }
    }
}

/// Both divergence directions between the sealed `chunks` rows and the
/// chunk objects on disk: (rows-without-bytes, bytes-without-rows).
fn divergence(db_keys: &HashSet<String>, disk_keys: &HashSet<String>) -> (u64, u64) {
    (
        db_keys.difference(disk_keys).count() as u64,
        disk_keys.difference(db_keys).count() as u64,
    )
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
        let cameras = (0..cameras)
            .map(|i| {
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
                cam
            })
            .collect();
        Self::launch(args, dir, cameras, detection_model, None)
    }

    /// Spawn the falcon binary over `cameras`, optionally under `pinned`, a
    /// wrapper command that execs it in place
    /// ([`cpu_budget::pinned_command`]).
    fn launch(
        args: &Args,
        dir: &Path,
        cameras: Vec<falcon_core::CameraConfig>,
        detection_model: Option<&Path>,
        pinned: Option<&[String]>,
    ) -> Self {
        let port = free_port();
        let ops_port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let ops_bind = format!("127.0.0.1:{ops_port}");

        let builder = ConfigBuilder::in_memory()
            .bind(&bind)
            .ops_bind(&ops_bind)
            .enable_ui(false)
            .public_origin(url::Url::parse(&format!("http://{bind}")).expect("origin"))
            .database_url(format!(
                "sqlite://{}?mode=rwc",
                dir.join("falcon.sqlite").display()
            ))
            .storage_filesystem(dir.join("segments"));
        let cfg_path = dir.join("falcon.toml");
        builder.write_toml(&cfg_path);
        // Cameras and the detector live in the database (adr/0046): import
        // them before the server starts, so it boots straight into them.
        let detection = detection_model.map(|model| falcon_core::DetectionConfig {
            enabled: true,
            model_path: model.to_path_buf(),
            ..falcon_core::DetectionConfig::default()
        });
        let import_path =
            testkit::write_import(dir.join("import.toml"), &cameras, detection.as_ref());
        let imported = Command::new(&args.falcon_bin)
            .args([
                "--config",
                cfg_path.to_str().expect("utf8 path"),
                "config",
                "import",
                import_path.to_str().expect("utf8 path"),
            ])
            .env_remove(YOLO_MODEL_ENV)
            .output()
            .unwrap_or_else(|e| panic!("run {} config import: {e}", args.falcon_bin.display()));
        assert!(
            imported.status.success(),
            "config import failed: {}",
            String::from_utf8_lossy(&imported.stderr)
        );

        let mut command = match pinned {
            Some([wrapper, wrapper_args @ ..]) => {
                let mut c = Command::new(wrapper);
                c.args(wrapper_args).arg(&args.falcon_bin);
                c
            }
            _ => Command::new(&args.falcon_bin),
        };
        command
            .args(["--config", cfg_path.to_str().expect("utf8 path"), "serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // The gating var is `FALCON_`-prefixed, so figment's env overlay
            // would otherwise reject it as an unknown config key (the config
            // denies unknown fields). Never leak it into the child.
            .env_remove(YOLO_MODEL_ENV);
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
            if let Ok(resp) = client.get(format!("{}/readyz", self.ops_base)).send().await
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

    /// `GET /api{path}`. The bench runs `dev-noauth`, which accepts any
    /// bearer token but still requires one.
    async fn api_get(&self, path: &str) -> serde_json::Value {
        let resp = reqwest::Client::new()
            .get(format!("{}/api{path}", self.base))
            .bearer_auth("bench")
            .send()
            .await
            .expect("api request");
        assert!(resp.status().is_success(), "{path}: {}", resp.status());
        resp.json().await.expect("api body")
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

    /// SIGKILL — no drain, no signal handler, nothing the process can do.
    /// The `crash-recovery` scenario exists to skip the graceful path that
    /// `boot-to-ready` already measures.
    fn sigkill(&mut self) {
        let _ = self.child.kill();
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

    /// Seed a SQLite file with a `chunks`-shaped table holding `keys`, each
    /// in the paired state.
    async fn seed_chunks_db(path: &Path, keys: &[(String, &str)]) {
        use sqlx::ConnectOptions as _;
        let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .connect()
            .await
            .expect("create seed db");
        sqlx::query("CREATE TABLE chunks (storage_key TEXT NOT NULL UNIQUE, state TEXT NOT NULL)")
            .execute(&mut conn)
            .await
            .expect("create table");
        for (key, state) in keys {
            sqlx::query("INSERT INTO chunks (storage_key, state) VALUES (?, ?)")
                .bind(key)
                .bind(state)
                .execute(&mut conn)
                .await
                .expect("insert row");
        }
        let _ = sqlx::Connection::close(conn).await;
    }

    #[tokio::test]
    async fn quick_check_detects_deliberate_corruption() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("falcon.sqlite");
        // Enough rows that the b-tree spans several 4 KiB pages, so stomping
        // page 2 hits live structure, not free space.
        let keys: Vec<(String, &str)> = (0..256)
            .map(|i| (format!("{}/chunk-{i:08}.chunk", "x".repeat(200)), "sealed"))
            .collect();
        seed_chunks_db(&db, &keys).await;
        assert!(
            quick_check_ok(&db).await,
            "healthy db must pass quick_check"
        );

        // Deliberate corruption: overwrite the start of page 2 in place.
        use std::io::{Seek as _, SeekFrom, Write as _};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&db)
            .expect("open db file");
        let len = file.metadata().expect("metadata").len();
        assert!(
            len > 3 * 4096,
            "seed db too small to corrupt mid-file: {len}"
        );
        file.seek(SeekFrom::Start(4096)).expect("seek");
        file.write_all(&[0xFF; 256]).expect("stomp page 2");
        drop(file);

        assert!(
            !quick_check_ok(&db).await,
            "quick_check must detect the corrupted page"
        );
    }

    #[tokio::test]
    async fn quick_check_fails_on_missing_db() {
        assert!(!quick_check_ok(Path::new("/no/such/dir/falcon.sqlite")).await);
    }

    #[tokio::test]
    async fn divergence_counts_both_directions() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("falcon.sqlite");
        let root = dir.path().join("segments");
        let rowed = "cameras/a/segments/recording-r/chunk-00000000.chunk";
        let row_without_bytes = "cameras/a/segments/recording-r/chunk-00000030.chunk";
        // Open: spooled, not uploaded, so its missing object is no divergence.
        let open = "cameras/a/segments/recording-r/chunk-00000060.chunk";
        seed_chunks_db(
            &db,
            &[
                (rowed.to_string(), "sealed"),
                (row_without_bytes.to_string(), "sealed"),
                (open.to_string(), "open"),
            ],
        )
        .await;

        // On disk: the rowed chunk, one orphan chunk (bytes-without-row),
        // an init segment and a readiness probe (both excluded by design).
        for key in [
            rowed,
            "cameras/a/segments/recording-ghost/chunk-00000000.chunk",
            "cameras/a/segments/recording-r/init.m4s",
            "_falcon/readiness-probe",
        ] {
            let path = root.join(key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, b"bytes").expect("write object");
        }

        let db_keys = sealed_chunk_keys(&db).await.expect("db keys");
        let disk_keys = media_object_keys(&root);
        assert_eq!(divergence(&db_keys, &disk_keys), (1, 1));
        assert!(disk_keys.contains(rowed));
        assert!(!db_keys.contains(open), "an open chunk has no object yet");
        assert!(
            !disk_keys.contains("cameras/a/segments/recording-r/init.m4s"),
            "init segments have no chunks row and must not count as divergence"
        );
    }

    #[test]
    fn sample_percentiles_null_below_two_samples() {
        assert!(sample_percentiles(&[]).is_null());
        assert!(sample_percentiles(&[1.0]).is_null());
        // Nearest-rank truncation, matching the api-search percentiles:
        // with 3 samples p50 → index 1, p99 → index (2 × 0.99) = 1.
        let value = sample_percentiles(&[3.0, 1.0, 2.0]);
        assert_eq!(value["p50_seconds"], 2.0);
        assert_eq!(value["p99_seconds"], 2.0);
        // With 21 samples p95/p99 land on the true upper tail.
        let many: Vec<f64> = (1..=21).map(f64::from).collect();
        let value = sample_percentiles(&many);
        assert_eq!(value["p50_seconds"], 11.0);
        assert_eq!(value["p95_seconds"], 20.0);
        assert_eq!(value["p99_seconds"], 20.0);
    }
}
