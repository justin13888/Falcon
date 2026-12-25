use super::cv::{cv_skipped, resolve_yolo_model};
use super::recovery::{
    divergence, media_object_keys, quick_check_ok, sample_percentiles, sealed_chunk_keys,
};
use super::scrape::{histogram_percentiles, histogram_quantile};
use super::*;
use std::ffi::OsString;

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
    let reason = resolve_yolo_model(Some(OsString::from("/no/such/yolo-model.onnx"))).unwrap_err();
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
