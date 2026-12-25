//! What a killed server loses, and how long it takes to be back.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;

use super::Args;
use super::server::Server;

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
pub(super) async fn crash_recovery(args: &Args, data_dir: &Path) -> serde_json::Value {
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
pub(super) fn sample_percentiles(samples: &[f64]) -> serde_json::Value {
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
pub(super) async fn quick_check_ok(db_path: &Path) -> bool {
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
pub(super) async fn sealed_chunk_keys(db_path: &Path) -> Result<HashSet<String>, sqlx::Error> {
    let mut conn = sqlite_connect(db_path).await?;
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT storage_key FROM chunks WHERE state = 'sealed'")
            .fetch_all(&mut conn)
            .await?;
    let _ = sqlx::Connection::close(conn).await;
    Ok(rows.into_iter().map(|(key,)| key).collect())
}

pub(super) async fn sqlite_connect(db_path: &Path) -> Result<sqlx::SqliteConnection, sqlx::Error> {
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
pub(super) fn media_object_keys(root: &Path) -> HashSet<String> {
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
pub(super) fn divergence(db_keys: &HashSet<String>, disk_keys: &HashSet<String>) -> (u64, u64) {
    (
        db_keys.difference(disk_keys).count() as u64,
        disk_keys.difference(db_keys).count() as u64,
    )
}
